use super::{
    article_xml, contact::ContactBook, decode_wcdb_text, has_table, message, write_export,
    Databases,
};
use crate::core::{
    accounts::{self, Db},
    paths::{lock_file, outside_source, private_subdir, write_private},
};
use anyhow::{bail, ensure, Context, Result};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    ffi::OsStr,
    fs::{self, File},
    io::{BufReader, BufWriter, ErrorKind, Write},
    path::{Path, PathBuf},
};
use time::{format_description::well_known::Rfc3339, OffsetDateTime};

#[derive(Default)]
pub struct Filter<'a> {
    pub account: Option<&'a str>,
    pub keyword: Option<&'a str>,
    pub since: Option<i64>,
    pub until: Option<i64>,
    pub limit: usize,
    pub offset: usize,
}

#[derive(Serialize)]
pub struct Article {
    pub account: String,
    pub account_username: String,
    pub title: String,
    pub digest: String,
    pub url: String,
    pub cover_url: Option<String>,
    pub published_at: Option<i64>,
    pub received_at: i64,
}

#[derive(Serialize)]
pub struct Results {
    pub articles: Vec<Article>,
    pub shards_read: usize,
    pub skipped_shards: Vec<String>,
    pub coverage: Diagnostics,
}

#[derive(Default, Serialize)]
pub struct Diagnostics {
    pub shards_total: usize,
    pub shards_read: usize,
    pub skipped_shards: Vec<String>,
    pub oldest_received_at: Option<i64>,
    pub newest_received_at: Option<i64>,
    pub shards: Vec<ShardReport>,
}

#[derive(Serialize)]
pub struct ShardReport {
    pub path: String,
    pub status: &'static str,
    pub reason: Option<String>,
    #[serde(flatten)]
    pub stats: ShardStats,
}

#[derive(Default, Serialize)]
pub struct ShardStats {
    pub tables: usize,
    pub rows_scanned: usize,
    pub articles_parsed: usize,
    pub oldest_received_at: Option<i64>,
    pub newest_received_at: Option<i64>,
    pub stopped_early: bool,
}

#[derive(Serialize)]
pub struct AccountSummary {
    pub account: String,
    pub account_username: String,
    pub from_contacts: bool,
    pub article_count: usize,
    pub oldest_received_at: Option<i64>,
    pub newest_received_at: Option<i64>,
}

#[derive(Serialize)]
pub struct AccountResults {
    pub accounts: Vec<AccountSummary>,
    pub total_accounts: usize,
    pub accounts_with_pushes: usize,
    pub coverage: Diagnostics,
}

/// 同一篇长链接的跟踪参数可变，用公众号、消息和图文序号去重。
fn identity(url: &str) -> String {
    let Ok(parsed) = reqwest::Url::parse(url) else {
        return url.to_owned();
    };
    if parsed.host_str() != Some("mp.weixin.qq.com") {
        return url.to_owned();
    }
    if parsed.path() == "/s" {
        let mut biz = None;
        let mut mid = None;
        let mut idx = None;
        for (key, value) in parsed.query_pairs() {
            match key.as_ref() {
                "__biz" => biz = Some(value),
                "mid" => mid = value.parse::<u64>().ok(),
                "idx" => idx = value.parse::<u64>().ok(),
                _ => {}
            }
        }
        if let (Some(biz), Some(mid), Some(idx)) = (biz.filter(|v| !v.is_empty()), mid, idx) {
            return format!("mp.weixin.qq.com/s:{mid}:{idx}:{biz}");
        }
    } else if parsed.path().strip_prefix("/s/").is_some_and(|slug| {
        !slug.is_empty()
            && slug
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
    }) {
        return format!("mp.weixin.qq.com{}", parsed.path());
    }
    url.to_owned()
}

#[derive(Default)]
struct Window {
    rows: BTreeMap<(i64, String), Article>,
    times: HashMap<String, i64>,
}

impl Window {
    fn insert(&mut self, article: Article, capacity: usize) {
        let time = article.received_at;
        let id = identity(&article.url);
        if let Some(&existing) = self.times.get(&id) {
            if existing >= time {
                return;
            }
            self.rows.remove(&(existing, id.clone()));
        }
        self.times.insert(id.clone(), time);
        self.rows.insert((time, id), article);
        if self.rows.len() > capacity {
            if let Some(((_, id), _)) = self.rows.pop_first() {
                self.times.remove(&id);
            }
        }
    }

    fn is_older_than_window(&self, time: i64, capacity: usize) -> bool {
        self.rows.len() == capacity
            && self
                .rows
                .first_key_value()
                .is_some_and(|((oldest, _), _)| time < *oldest)
    }
}

fn columns(db: &Connection, table: &str) -> Result<HashSet<String>> {
    Ok(db
        .prepare("SELECT name FROM pragma_table_info(?1)")?
        .query_map([table], |row| {
            Ok(row.get::<_, String>(0)?.to_ascii_lowercase())
        })?
        .collect::<rusqlite::Result<_>>()?)
}

fn article_tables(db: &Connection) -> Result<Vec<String>> {
    let tables: Vec<String> = db
        .prepare(
            "SELECT name FROM main.sqlite_schema WHERE type='table' AND name GLOB 'Msg_*' ORDER BY name",
        )?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(tables
        .into_iter()
        .filter(|table| {
            table
                .strip_prefix("Msg_")
                .is_some_and(|hash| hash.len() == 32 && hash.bytes().all(|b| b.is_ascii_hexdigit()))
        })
        .collect())
}

fn names_in_shard(db: &Connection) -> Result<HashMap<i64, String>> {
    if !has_table(db, "Name2Id")? || !columns(db, "Name2Id")?.contains("user_name") {
        return Ok(HashMap::new());
    }
    Ok(db
        .prepare("SELECT rowid, user_name FROM Name2Id WHERE user_name != ''")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?)
}

struct Search<'a> {
    book: &'a ContactBook,
    contact_names: HashMap<String, &'a str>,
    exact_account: Option<&'a str>,
    account: Option<String>,
    keyword: Option<String>,
    since: i64,
    until: i64,
}

enum Event {
    Message,
    Article(Article),
}

impl<'a> Search<'a> {
    fn new(book: &'a ContactBook, filter: &Filter<'_>) -> Self {
        Self {
            book,
            contact_names: book
                .usernames()
                .map(|s| (message::table_name(s), s.as_str()))
                .collect(),
            exact_account: filter
                .account
                .and_then(|query| book.get(query))
                .map(|contact| contact.username.as_str()),
            account: filter.account.map(str::to_lowercase),
            keyword: filter.keyword.map(str::to_lowercase),
            since: filter.since.unwrap_or(i64::MIN),
            until: filter.until.unwrap_or(i64::MAX),
        }
    }

    fn matches_account(&self, username: &str, name: &str) -> bool {
        if let Some(exact) = self.exact_account {
            exact == username
        } else {
            self.account.as_ref().is_none_or(|term| {
                username.to_lowercase().contains(term) || name.to_lowercase().contains(term)
            })
        }
    }

    fn read_shard<T>(
        &self,
        db: &Connection,
        mut output: T,
        stop: &impl Fn(&T, i64) -> bool,
        visit: &impl Fn(&mut T, Article),
    ) -> Result<(T, ShardStats)> {
        let tables = article_tables(db)?;
        let mut stats = ShardStats {
            tables: tables.len(),
            ..ShardStats::default()
        };
        if tables.is_empty() {
            return Ok((output, stats));
        }
        let names = names_in_shard(db)?;
        let shard_names: HashMap<_, _> = names
            .values()
            .map(|username| (message::table_name(username), username.as_str()))
            .collect();
        for table in tables {
            let mut table_key = table.clone();
            table_key[4..].make_ascii_lowercase();
            let account = shard_names
                .get(&table_key)
                .or_else(|| self.contact_names.get(&table_key))
                .copied();
            if let Some(account) = account {
                if !self.matches_account(account, self.book.name(account)) {
                    continue;
                }
            }
            self.read_table(db, &table, account, &names, |time, event| {
                match event {
                    Event::Message => {
                        if stop(&output, time) {
                            stats.stopped_early = true;
                            return false;
                        }
                        stats.rows_scanned += 1;
                        update_bounds(
                            &mut stats.oldest_received_at,
                            &mut stats.newest_received_at,
                            time,
                        );
                    }
                    Event::Article(article) => {
                        stats.articles_parsed += 1;
                        visit(&mut output, article);
                    }
                }
                true
            })
            .with_context(|| format!("读取 {table} 失败"))?;
        }
        Ok((output, stats))
    }

    fn read_table(
        &self,
        db: &Connection,
        table: &str,
        account: Option<&str>,
        names: &HashMap<i64, String>,
        mut dispatch: impl FnMut(i64, Event) -> bool,
    ) -> Result<()> {
        let columns = columns(db, table)?;
        let optional = |column| {
            if columns.contains(column) {
                column
            } else {
                "NULL"
            }
        };
        ensure!(
            columns.contains("create_time")
                && (columns.contains("message_content") || columns.contains("compress_content")),
            "不支持的公众号消息表结构"
        );
        // 表名已限制为 Msg_ 加十六进制哈希。字段名取固定白名单。
        let mut statement = db.prepare(&format!(
            "SELECT create_time, {}, {}, {}, {} FROM \"{table}\"
             WHERE create_time BETWEEN ?1 AND ?2
             ORDER BY create_time DESC",
            optional("message_content"),
            optional("compress_content"),
            optional("wcdb_ct_message_content"),
            optional("real_sender_id"),
        ))?;
        let mut rows = statement.query([self.since, self.until])?;
        while let Some(row) = rows.next()? {
            let received_at = row.get(0)?;
            let sender: Option<i64> = row.get(4)?;
            let username = account
                .or_else(|| sender.and_then(|id| names.get(&id)).map(String::as_str))
                .unwrap_or(table);
            let name = self.book.name(username);
            if !self.matches_account(username, name) {
                continue;
            }
            if !dispatch(received_at, Event::Message) {
                break;
            }
            let raw = decode_wcdb_text(row.get_ref(1)?, row.get(3)?);
            let mut payload = article_xml::parse(&raw);
            if payload.is_empty() {
                payload = article_xml::parse(&decode_wcdb_text(row.get_ref(2)?, None));
            }
            for article in payload {
                if self.keyword.as_ref().is_some_and(|term| {
                    ![&article.title, &article.digest, &article.url]
                        .iter()
                        .any(|field| field.to_lowercase().contains(term))
                }) {
                    continue;
                }
                dispatch(
                    received_at,
                    Event::Article(Article {
                        account: name.to_owned(),
                        account_username: username.to_owned(),
                        title: article.title,
                        digest: article.digest,
                        url: article.url,
                        cover_url: article.cover_url,
                        published_at: article.published_at,
                        received_at,
                    }),
                );
            }
        }
        Ok(())
    }
}

fn update_bounds(oldest: &mut Option<i64>, newest: &mut Option<i64>, time: i64) {
    *oldest = Some(oldest.map_or(time, |current| current.min(time)));
    *newest = Some(newest.map_or(time, |current| current.max(time)));
}

fn shards<'a>(dbs: &'a Databases<'_>) -> Vec<&'a Db> {
    let mut shards: Vec<_> = dbs
        .dbs
        .iter()
        .filter(|db| accounts::is_article_shard(&db.rel_path))
        .collect();
    shards.sort_by_key(|db| {
        let number = db
            .rel_path
            .trim_start_matches("message/biz_message_")
            .trim_end_matches(".db")
            .trim_start_matches('0');
        std::cmp::Reverse((number.len(), number, &db.rel_path))
    });
    shards
}

fn scan_shards<T: Default>(
    dbs: &Databases<'_>,
    search: &Search<'_>,
    stop: impl Fn(&T, i64) -> bool,
    visit: impl Fn(&mut T, Article),
    mut merge: impl FnMut(T),
) -> Diagnostics {
    let shards = shards(dbs);
    let mut coverage = Diagnostics {
        shards_total: shards.len(),
        ..Diagnostics::default()
    };
    for shard in shards {
        let result = dbs.read(&shard.rel_path, |db| {
            search.read_shard(db, T::default(), &stop, &visit)
        });
        let (status, reason, stats) = match result {
            Ok((local, stats)) => {
                coverage.shards_read += 1;
                for time in [stats.oldest_received_at, stats.newest_received_at]
                    .into_iter()
                    .flatten()
                {
                    update_bounds(
                        &mut coverage.oldest_received_at,
                        &mut coverage.newest_received_at,
                        time,
                    );
                }
                merge(local);
                ("readable", None, stats)
            }
            Err(error) => {
                let status = if !shard.is_plaintext
                    && dbs
                        .store
                        .keys
                        .get(&shard.rel_path)
                        .is_none_or(|key| shard.salt_hex.as_ref() != Some(&key.salt_hex))
                {
                    "missing-key"
                } else {
                    "unreadable"
                };
                let reason = format!("{error:#}");
                eprintln!("警告：跳过公众号分片 {}：{reason}", shard.rel_path);
                coverage.skipped_shards.push(shard.rel_path.clone());
                (status, Some(reason), ShardStats::default())
            }
        };
        coverage.shards.push(ShardReport {
            path: shard.rel_path.clone(),
            status,
            reason,
            stats,
        });
    }
    coverage
}

fn ensure_readable(coverage: &Diagnostics) -> Result<()> {
    ensure!(
        coverage.shards_total > 0,
        "未找到公众号消息分片 biz_message_*.db"
    );
    ensure!(
        coverage.shards_read > 0,
        "没有可读的公众号消息分片。可用 articles status 检查状态"
    );
    Ok(())
}

pub fn list(dbs: &Databases<'_>, book: &ContactBook, filter: &Filter<'_>) -> Result<Results> {
    if filter.limit == 0 {
        let shards_total = shards(dbs).len();
        ensure!(shards_total > 0, "未找到公众号消息分片 biz_message_*.db");
        return Ok(Results {
            articles: Vec::new(),
            shards_read: 0,
            skipped_shards: Vec::new(),
            coverage: Diagnostics {
                shards_total,
                ..Diagnostics::default()
            },
        });
    }
    let capacity = filter.offset.saturating_add(filter.limit);
    let mut window = Window::default();
    let coverage = scan_shards(
        dbs,
        &Search::new(book, filter),
        |window: &Window, time| window.is_older_than_window(time, capacity),
        |window, article| window.insert(article, capacity),
        |local| {
            for article in local.rows.into_values() {
                window.insert(article, capacity);
            }
        },
    );
    ensure_readable(&coverage)?;
    Ok(Results {
        articles: window
            .rows
            .into_values()
            .rev()
            .skip(filter.offset)
            .take(filter.limit)
            .collect(),
        shards_read: coverage.shards_read,
        skipped_shards: coverage.skipped_shards.clone(),
        coverage,
    })
}

pub fn diagnose(dbs: &Databases<'_>, book: &ContactBook) -> Diagnostics {
    scan_shards(
        dbs,
        &Search::new(book, &Filter::default()),
        |(): &(), _| false,
        |(), _| {},
        |()| {},
    )
}

#[derive(Default)]
struct AccountObserved {
    articles: HashSet<String>,
    oldest: Option<i64>,
    newest: Option<i64>,
}

pub fn account_summary(
    dbs: &Databases<'_>,
    book: &ContactBook,
    filter: &Filter<'_>,
) -> Result<AccountResults> {
    let search = Search::new(book, filter);
    let mut accounts = BTreeMap::<String, AccountObserved>::new();
    if filter.keyword.is_none() {
        for username in book.usernames() {
            if let Some(contact) = book.get(username) {
                if contact.kind == "official"
                    && search.matches_account(username, book.name(username))
                {
                    accounts.entry(username.clone()).or_default();
                }
            }
        }
    }
    let coverage = scan_shards(
        dbs,
        &search,
        |_: &BTreeMap<String, AccountObserved>, _| false,
        |local, article| {
            let observed = local.entry(article.account_username).or_default();
            observed.articles.insert(identity(&article.url));
            update_bounds(
                &mut observed.oldest,
                &mut observed.newest,
                article.received_at,
            );
        },
        |local| {
            for (username, observed) in local {
                let merged = accounts.entry(username).or_default();
                merged.articles.extend(observed.articles);
                for time in [observed.oldest, observed.newest].into_iter().flatten() {
                    update_bounds(&mut merged.oldest, &mut merged.newest, time);
                }
            }
        },
    );
    let mut accounts: Vec<_> = accounts
        .into_iter()
        .map(|(account_username, observed)| AccountSummary {
            account: book.name(&account_username).to_string(),
            from_contacts: book.get(&account_username).is_some(),
            account_username,
            article_count: observed.articles.len(),
            oldest_received_at: observed.oldest,
            newest_received_at: observed.newest,
        })
        .collect();
    accounts.sort_by(|a, b| {
        b.newest_received_at
            .cmp(&a.newest_received_at)
            .then_with(|| a.account.cmp(&b.account))
            .then_with(|| a.account_username.cmp(&b.account_username))
    });
    let total_accounts = accounts.len();
    let accounts_with_pushes = accounts
        .iter()
        .filter(|account| account.article_count > 0)
        .count();
    Ok(AccountResults {
        accounts: accounts
            .into_iter()
            .skip(filter.offset)
            .take(filter.limit)
            .collect(),
        total_accounts,
        accounts_with_pushes,
        coverage,
    })
}

#[derive(Serialize, Deserialize)]
struct Receipts {
    version: u32,
    delivered: BTreeSet<String>,
}

impl Receipts {
    fn load(path: &Path) -> Result<Self> {
        match fs::symlink_metadata(path) {
            Ok(meta) => ensure!(meta.is_file(), "公众号推送进度文件无效"),
            Err(error) if error.kind() == ErrorKind::NotFound => {
                return Ok(Self {
                    version: 1,
                    delivered: BTreeSet::new(),
                });
            }
            Err(error) => return Err(error).context("读取公众号推送进度文件失败"),
        }
        let state: Self = serde_json::from_reader(BufReader::new(File::open(path)?))
            .context("公众号推送进度文件损坏")?;
        ensure!(state.version == 1, "公众号推送进度文件版本不兼容");
        Ok(state)
    }
}

struct PendingReceiptUpdate {
    path: PathBuf,
    state: Receipts,
    _lock: File,
}

#[derive(Serialize)]
pub struct NewResults {
    pub articles: Vec<Article>,
    pub has_more: bool,
    pub peek: bool,
    pub coverage: Diagnostics,
    #[serde(skip)]
    pending: Option<PendingReceiptUpdate>,
}

impl NewResults {
    /// 输出成功后记录本页，避免断开的输出管道使推送被标记为已交付。
    pub fn acknowledge(self) -> Result<()> {
        if let Some(pending) = self.pending {
            write_private(&pending.path, &serde_json::to_vec(&pending.state)?)
                .context("保存公众号推送进度失败")?;
        }
        Ok(())
    }
}

#[derive(Default)]
struct NewRows {
    rows: BTreeMap<(i64, String), Article>,
    has_more: bool,
}

impl NewRows {
    fn insert(&mut self, order: (i64, String), article: Article, limit: usize) {
        self.rows.entry(order).or_insert(article);
        if self.rows.len() > limit {
            self.rows.pop_last();
            self.has_more = true;
        }
    }
}

fn receipt_key(article: &Article) -> String {
    let mut digest = Sha256::new();
    digest.update(article.received_at.to_be_bytes());
    digest.update(identity(&article.url).as_bytes());
    format!("{:x}", digest.finalize())
}

pub fn new_articles(
    dbs: &Databases<'_>,
    book: &ContactBook,
    data: &Path,
    limit: usize,
    peek: bool,
) -> Result<NewResults> {
    ensure!(limit > 0, "增量查询条数必须大于零");
    let source = dbs.root.canonicalize()?;
    let mut hash = Sha256::new();
    hash.update(source.as_os_str().as_encoded_bytes());
    hash.update([0]);
    hash.update(dbs.wxid.as_bytes());
    let relative = Path::new("article-cursors").join(format!("{:x}", hash.finalize()));
    let (dir, lock) = if peek {
        (outside_source(dbs.root, &data.join(relative))?, None)
    } else {
        let dir = private_subdir(dbs.root, data, &relative)?;
        let lock = lock_file(&dir, OsStr::new("receipts.lock"))?;
        (dir, Some(lock))
    };
    let path = dir.join("receipts.json");
    outside_source(dbs.root, &path)?;
    let mut state = Receipts::load(&path)?;
    let mut all = NewRows::default();
    let coverage = scan_shards(
        dbs,
        &Search::new(book, &Filter::default()),
        |_: &NewRows, _| false,
        |local, article| {
            let key = receipt_key(&article);
            if !state.delivered.contains(&key) {
                local.insert((article.received_at, key), article, limit);
            }
        },
        |local| {
            all.has_more |= local.has_more;
            for (order, article) in local.rows {
                all.insert(order, article, limit);
            }
        },
    );
    ensure_readable(&coverage)?;
    let mut articles = Vec::with_capacity(all.rows.len());
    for ((_, key), article) in all.rows.into_iter().rev() {
        if lock.is_some() {
            state.delivered.insert(key);
        }
        articles.push(article);
    }
    let pending = lock
        .filter(|_| !articles.is_empty())
        .map(|lock| PendingReceiptUpdate {
            path,
            state,
            _lock: lock,
        });
    Ok(NewResults {
        articles,
        has_more: all.has_more,
        peek,
        coverage,
        pending,
    })
}

fn markdown_text(value: &str) -> String {
    let mut text = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '\\' | '\x60' | '*' | '_' | '#' | '!' | '[' | ']' => {
                text.push('\\');
                text.push(ch);
            }
            '<' => text.push_str("&lt;"),
            '>' => text.push_str("&gt;"),
            '&' => text.push_str("&amp;"),
            '\r' | '\n' => text.push(' '),
            c => text.push(c),
        }
    }
    text
}

pub fn export(root: &Path, out: &Path, format: &str, rows: &[Article]) -> Result<()> {
    write_export(root, out, |file| {
        let mut w = BufWriter::new(file);
        match format {
            "json" => {
                serde_json::to_writer_pretty(&mut w, rows)?;
                writeln!(w)?;
            }
            "jsonl" => {
                for article in rows {
                    serde_json::to_writer(&mut w, article)?;
                    writeln!(w)?;
                }
            }
            "md" => {
                writeln!(w, "# 微信公众号文章")?;
                for article in rows {
                    let time = OffsetDateTime::from_unix_timestamp(article.received_at)
                        .ok()
                        .and_then(|time| time.format(&Rfc3339).ok())
                        .unwrap_or_else(|| article.received_at.to_string());
                    writeln!(
                        w,
                        "\n## {}\n\n{} · {}\n\n<{}>",
                        markdown_text(&article.title),
                        markdown_text(&article.account),
                        time,
                        article.url,
                    )?;
                    if !article.digest.is_empty() {
                        writeln!(w, "\n{}", markdown_text(&article.digest))?;
                    }
                }
            }
            _ => bail!("不支持的文章导出格式 {format}"),
        }
        w.flush()?;
        Ok(())
    })
}
