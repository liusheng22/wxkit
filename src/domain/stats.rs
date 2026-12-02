use super::{
    contact::ContactBook,
    message::{visit_shards, Sample},
    Databases,
};
use anyhow::Result;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashSet};

#[derive(Clone, Copy, Default)]
struct Counts {
    total: u64,
    sent: u64,
}

#[derive(Clone, Default)]
struct Stats {
    counts: Counts,
    by_hour: [u64; 24],
    by_type: BTreeMap<&'static str, u64>,
    // 全局按会话分组；单会话按发送者分组，None 表示未知发送者。
    ranking: BTreeMap<Option<String>, Counts>,
}

impl Stats {
    fn count(&mut self, msg: Sample<'_>, single: bool) {
        let sent = u64::from(msg.is_self);
        self.counts.total += 1;
        self.counts.sent += sent;
        self.by_hour[(msg.create_time.rem_euclid(86_400) / 3600) as usize] += 1;
        *self.by_type.entry(msg.msg_type).or_default() += 1;
        let key = if single {
            msg.sender.map(str::to_owned)
        } else {
            Some(msg.username.to_owned())
        };
        let counts = self.ranking.entry(key).or_default();
        counts.total += 1;
        counts.sent += sent;
    }
}

pub fn query(
    dbs: &Databases<'_>,
    book: &ContactBook,
    chat: Option<&str>,
    since: Option<i64>,
    until: Option<i64>,
    top: usize,
) -> Result<Value> {
    let chat = chat
        .map(|q| -> Result<&str> { Ok(book.resolve_chat(q)?.map_or(q, |c| &c.username)) })
        .transpose()?;
    let mut stats = Stats::default();
    let mut seen = HashSet::new();
    let skipped = visit_shards(dbs, book, |shard| {
        let mut next = stats.clone();
        let mut ids = HashSet::new();
        shard.samples(chat, since, until, |msg| {
            if msg.server_id == 0 || (!seen.contains(&msg.server_id) && ids.insert(msg.server_id)) {
                next.count(msg, chat.is_some());
            }
        })?;
        seen.extend(ids);
        stats = next;
        Ok(())
    })?;
    let mut result = json!({
        "total_messages":stats.counts.total, "sent_messages":stats.counts.sent,
        "received_messages":stats.counts.total-stats.counts.sent, "by_type":stats.by_type,
        "by_hour":stats.by_hour, "skipped_shards":skipped,
    });
    let mut ranking: Vec<_> = stats.ranking.into_iter().collect();
    let active = ranking.len();
    // 稳定排序保留 BTreeMap 按标识排列的同分顺序。
    ranking.sort_by_key(|(_, counts)| std::cmp::Reverse(counts.total));
    ranking.truncate(top.min(100));
    if let Some(chat) = chat {
        result["chat_username"] = json!(chat);
        result["chat_name"] = json!(book.name(chat));
        result["is_group"] = json!(chat.ends_with("@chatroom"));
        result["top_senders"] = json!(ranking
            .into_iter()
            .map(|(sender, counts)| json!({
                "sender_username":sender, "sender_name":sender.as_deref().map(|s| book.name(s)),
                "is_self":counts.sent>0, "count":counts.total,
            }))
            .collect::<Vec<_>>());
    } else {
        result["active_chats"] = json!(active);
        result["top_chats"] = json!(ranking.into_iter().map(|(name, counts)| {
            let username = name.expect("全局统计使用会话标识");
            json!({"username":username, "display_name":book.name(&username), "is_group":username.ends_with("@chatroom"),
                "count":counts.total, "sent_count":counts.sent, "received_count":counts.total-counts.sent})
        }).collect::<Vec<_>>());
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hour_buckets_wrap_at_utc_midnight() {
        let mut stats = Stats::default();
        for ts in [-1, 0, 3599, 3600, 86_399, 86_400] {
            stats.count(
                Sample {
                    username: "room",
                    sender: None,
                    is_self: false,
                    server_id: 0,
                    create_time: ts,
                    msg_type: "text",
                },
                true,
            );
        }
        assert_eq!(stats.by_hour[23], 2);
        assert_eq!(stats.by_hour[0], 3);
        assert_eq!(stats.by_hour[1], 1);
        assert_eq!(stats.ranking[&None].total, 6);
    }
}
