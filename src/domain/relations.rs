use super::{
    contact,
    message::{self, Message},
    report::{reply_minutes, REPLY_WINDOW},
    session::{self, Notification, NotificationLayout},
    Databases,
};
use crate::cli::contact_book_or_empty;
use anyhow::Result;
use serde_json::{json, Value};
use std::{cmp::Reverse, collections::BTreeMap};
use time::OffsetDateTime;

const DAY: i64 = 86400;

#[derive(clap::Args)]
pub struct At {
    /// 分析截止时间，默认当前时间
    #[arg(long, allow_negative_numbers = true)]
    as_of: Option<String>,
    /// 日期和时间的固定时区偏移，如 +08:00
    #[arg(long, allow_hyphen_values = true)]
    tz: Option<String>,
}

#[derive(clap::Subcommand)]
pub enum Command {
    /// 查找可能待回复的会话
    Awaiting {
        #[command(flatten)]
        at: At,
        /// 回看天数，至少 1 天
        #[arg(long,default_value_t=30,value_parser=clap::value_parser!(u32).range(1..))]
        days: u32,
        /// 包含群聊
        #[arg(long)]
        include_groups: bool,
        /// 包含已识别的免打扰会话
        #[arg(long)]
        include_muted: bool,
        /// 按指定平台的通知字段判断免打扰状态
        #[arg(long)]
        notification_layout: Option<NotificationLayout>,
        /// 最多返回的会话数
        #[arg(long, default_value_t = 30)]
        limit: usize,
    },
    /// 比较近期与此前基线期的日均互动量
    Bonds {
        #[command(flatten)]
        at: At,
        /// 近期窗口天数，至少 1 天
        #[arg(long,default_value_t=30,value_parser=clap::value_parser!(u32).range(1..))]
        recent_days: u32,
        /// 近期窗口之前的基线天数，至少 1 天
        #[arg(long,default_value_t=90,value_parser=clap::value_parser!(u32).range(1..))]
        baseline_days: u32,
        /// 近期与基线合计的最低消息数
        #[arg(long, default_value_t = 3)]
        min_messages: u32,
        /// 包含群聊
        #[arg(long)]
        include_groups: bool,
        /// 按变化率升降序、近期条数或末次时间排序
        #[arg(long,default_value="change-asc",value_parser=["change-asc","change-desc","active","last-time"])]
        sort: String,
        /// 最多返回的会话数
        #[arg(long, default_value_t = 30)]
        limit: usize,
    },
}

#[derive(Default)]
struct Conversation {
    latest: Option<Message>,
    points: Vec<(i64, &'static str)>,
    errors: usize,
}
fn bond(
    id: &str,
    name: &str,
    items: &[(i64, &'static str)],
    now: i64,
    recent: u32,
    baseline: u32,
) -> Value {
    let start = now.saturating_sub(i64::from(recent) * DAY);
    let split = items.partition_point(|m| m.0 < start);
    let n = items.len() - split;
    let rate = n as f64 / recent as f64;
    let base = split as f64 / baseline as f64;
    let change = (split != 0).then_some(rate / base - 1.);
    let distribution = |items: &[(i64, &str)]| {
        let sent = items.iter().filter(|m| m.1 == "self").count();
        let received = items.iter().filter(|m| m.1 == "other").count();
        json!({"sent":sent,"received":received,"unknown_sender":items.len()-sent-received})
    };
    let sent = items.iter().filter(|m| m.1 == "self").count();
    let mut excluded = 0usize;
    let mut replies: Vec<_> = items
        .windows(2)
        .filter(|w| w[0].1 != "unknown" && w[1].1 != "unknown" && w[0].1 != w[1].1)
        .map(|w| w[1].0.saturating_sub(w[0].0))
        .filter(|&gap| {
            excluded += usize::from(gap > REPLY_WINDOW);
            gap <= REPLY_WINDOW
        })
        .collect();
    let last = items.last().unwrap().0;
    json!({"chat_username":id,"chat_name":name,"recent_count":n,"baseline_count":split,
        "sample_size":items.len(),"recent_distribution":distribution(&items[split..]),"baseline_distribution":distribution(&items[..split]),"is_group":id.ends_with("@chatroom"),
        "recent_since":start,"recent_until":now,"baseline_since":start.saturating_sub(i64::from(baseline)*DAY),"baseline_until":start.saturating_sub(1),
        "recent_per_day":rate,"baseline_per_day":base,"change_ratio":change,
        "reply_sample_count":replies.len(),"reply_excluded_gap_count":excluded,
        "sent_ratio":sent as f64/items.len() as f64,"median_reply_minutes":reply_minutes(&mut replies).0,
        "last_time":last,"days_since_last":(now-last)/DAY})
}

pub fn run(
    dbs: &Databases<'_>,
    cmd: &Command,
    default_layout: NotificationLayout,
) -> Result<Value> {
    let (at, days, groups, limit) = match cmd {
        Command::Awaiting {
            at,
            days,
            include_groups,
            limit,
            ..
        } => (at, i64::from(*days), *include_groups, *limit),
        Command::Bonds {
            at,
            recent_days,
            baseline_days,
            include_groups,
            limit,
            ..
        } => (
            at,
            i64::from(*recent_days) + i64::from(*baseline_days),
            *include_groups,
            *limit,
        ),
    };
    let now = message::time_range_in_offset(None, at.as_of.as_deref(), at.tz.as_deref())?
        .1
        .unwrap_or_else(|| OffsetDateTime::now_utc().unix_timestamp());
    let book = contact_book_or_empty(dbs);
    let chats = vec![];
    let range = (Some(now.saturating_sub(days * DAY)), Some(now));
    let (parts, skipped) = message::analyze(
        dbs,
        &book,
        &chats,
        range,
        &[],
        |part: &mut BTreeMap<String, Conversation>, mut m| {
            if matches!(m.msg_type, "system" | "revoke") {
                return;
            }
            let id = m.chat_username.as_str();
            if matches!(contact::kind(id, 1), "system" | "official")
                || (!groups && id.ends_with("@chatroom"))
                || matches!(
                    id,
                    "brandsessionholder"
                        | "brandservicesessionholder"
                        | "@placeholder_foldgroup"
                        | "notifymessage"
                        | "weixinteam"
                        | "notification_messages"
                )
            {
                return;
            }
            let items = part.entry(m.chat_username.clone()).or_default();
            items.errors += usize::from(m.decode_error);
            match cmd {
                Command::Awaiting { .. } => {
                    if items
                        .latest
                        .as_ref()
                        .is_none_or(|last| last.position() < m.position())
                    {
                        m.raw = None;
                        items.latest = Some(m);
                    }
                }
                Command::Bonds { .. } => items.points.push((m.create_time, m.sender_role)),
            }
        },
    )?;
    let mut conversations = BTreeMap::<String, Conversation>::new();
    for (id, items) in parts.into_iter().flatten() {
        let all = conversations.entry(id).or_default();
        all.points.extend(items.points);
        all.errors += items.errors;
        if let Some(m) = items.latest {
            if all
                .latest
                .as_ref()
                .is_none_or(|last| last.position() < m.position())
            {
                all.latest = Some(m);
            }
        }
    }
    let errors: usize = conversations.values().map(|c| c.errors).sum();
    let mut rows = vec![];
    let mut mute_unknown_count = 0usize;
    let mut filtered_low_volume_count = 0usize;
    for (id, mut items) in conversations {
        match cmd {
            Command::Awaiting {
                include_muted,
                notification_layout,
                ..
            } => {
                let last = items.latest.unwrap();
                if last.sender_role != "other" {
                    continue;
                }
                let notification = session::notification(
                    &book,
                    &id,
                    notification_layout.unwrap_or(default_layout),
                );
                match notification {
                    Notification::Muted if !include_muted => continue,
                    Notification::Unknown => mute_unknown_count += 1,
                    _ => (),
                }
                rows.push(json!({"chat_username":last.chat_username,"chat_name":last.chat_name,
                        "last_sender":last.sender_name,"last_time":last.create_time,"waiting_hours":(now-last.create_time) as f64/3600.,
                        "notification":notification,"is_group":id.ends_with("@chatroom"),"sender_role":last.sender_role,"source_shard":last.source_shard,"local_id":last.local_id,"snippet":last.content.chars().take(120).collect::<String>(),"server_id":last.server_id}));
            }
            Command::Bonds {
                recent_days,
                baseline_days,
                min_messages,
                ..
            } => {
                if items.points.len() < *min_messages as usize {
                    filtered_low_volume_count += 1;
                    continue;
                }
                items.points.sort_by_key(|p| p.0);
                rows.push(bond(
                    &id,
                    book.name(&id),
                    &items.points,
                    now,
                    *recent_days,
                    *baseline_days,
                ));
            }
        }
    }
    match cmd {
        Command::Awaiting { .. } => rows.sort_by_key(|r| r["last_time"].as_i64()),
        Command::Bonds { sort, .. } => match sort.as_str() {
            "last-time" => rows.sort_by_key(|r| r["last_time"].as_i64()),
            "active" => rows.sort_by_key(|r| Reverse(r["recent_count"].as_u64())),
            _ => {
                let ratio = |r: &Value| r["change_ratio"].as_f64().unwrap_or(f64::INFINITY);
                rows.sort_by(|a, b| {
                    let order = ratio(a).total_cmp(&ratio(b));
                    if sort == "change-desc" {
                        order.reverse()
                    } else {
                        order
                    }
                });
            }
        },
    }
    let count = rows.len();
    rows.truncate(limit);
    let mut result = json!({"as_of":now,"since":range.0,"until":range.1,"tz":message::timezone(at.tz.as_deref())?,"decode_error_count":errors,"count":count,"items":rows,"skipped_shards":skipped.skipped_shards,"shard_errors":skipped.shard_errors});
    match cmd {
        Command::Awaiting { .. } => result["mute_unknown_count"] = json!(mute_unknown_count),
        Command::Bonds { .. } => {
            result["filtered_low_volume_count"] = json!(filtered_low_volume_count)
        }
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn window_split() {
        let b = bond(
            "id",
            "n",
            &[(0, "unknown"), (DAY, "self"), (DAY + 1, "other")],
            2 * DAY,
            1,
            1,
        );
        assert_eq!(b["baseline_distribution"]["unknown_sender"], 1);
        assert_eq!(b["change_ratio"], 1.0);
        assert_eq!(b["reply_sample_count"], 1);
    }
}
