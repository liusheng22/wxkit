use anyhow::{ensure, Context, Result};

fn word(bytes: &[u8]) -> u32 {
    u32::from_be_bytes(bytes[..4].try_into().unwrap())
}

pub fn wal_checksum(data: &[u8], mut a: u32, mut b: u32, big: bool) -> (u32, u32) {
    let read = |bytes: &[u8]| {
        let value = bytes.try_into().unwrap();
        if big {
            u32::from_be_bytes(value)
        } else {
            u32::from_le_bytes(value)
        }
    };
    for pair in data.as_chunks::<8>().0 {
        a = a.wrapping_add(read(&pair[..4])).wrapping_add(b);
        b = b.wrapping_add(read(&pair[4..])).wrapping_add(a);
    }
    (a, b)
}

struct Transaction<'a> {
    db_size_after: u32,
    pages: Vec<(u32, &'a [u8])>,
}

fn collect_wal_transactions(wal: &[u8], page_size: usize) -> Vec<Transaction<'_>> {
    let mut transactions = Vec::new();
    if wal.len() < 32 {
        return transactions;
    }
    let big = match word(wal) {
        0x377f0682 => false,
        0x377f0683 => true,
        _ => return transactions,
    };
    // magic 仅决定输入字的端序，头部和帧中存储的校验和恒为大端。
    let mut chain = wal_checksum(&wal[..24], 0, 0, big);
    if word(&wal[4..]) != 3007000
        || word(&wal[8..]) as usize != page_size
        || chain != (word(&wal[24..]), word(&wal[28..]))
    {
        return transactions;
    }
    let mut pending = Vec::new();
    for frame in wal[32..].chunks_exact(24 + page_size) {
        let page_no = word(frame);
        let commit_size = word(&frame[4..]);
        if page_no == 0 || frame[8..16] != wal[16..24] {
            break;
        }
        let mid = wal_checksum(&frame[..8], chain.0, chain.1, big);
        chain = wal_checksum(&frame[24..], mid.0, mid.1, big);
        if chain != (word(&frame[16..]), word(&frame[20..])) {
            break;
        }
        pending.push((page_no, &frame[24..]));
        if commit_size != 0 {
            transactions.push(Transaction {
                db_size_after: commit_size,
                pages: std::mem::take(&mut pending),
            });
        }
    }
    transactions
}

pub fn replay(
    db: &mut Vec<u8>,
    wal: &[u8],
    page_size: usize,
    mut decode: impl FnMut(u32, &[u8]) -> Result<Vec<u8>>,
) -> Result<()> {
    for tx in collect_wal_transactions(wal, page_size) {
        let count = tx.db_size_after as usize;
        let length = count.checked_mul(page_size).context("WAL 提交页数溢出")?;
        // 防止损坏的小帧声称需要分配数 TB。SQLite 可跳过一页锁字节区。
        ensure!(
            count <= db.len() / page_size + tx.pages.len() + 1,
            "WAL 提交页数异常"
        );
        let mut decoded = Vec::with_capacity(tx.pages.len());
        for (page_no, image) in tx.pages {
            ensure!(page_no <= tx.db_size_after, "WAL 页号越界");
            let bytes = decode(page_no, image).context("WAL 页完整性校验失败")?;
            ensure!(bytes.len() == page_size, "WAL 页长度异常");
            decoded.push(((page_no as usize - 1) * page_size, bytes));
        }
        db.resize(length, 0);
        for (offset, bytes) in decoded {
            db[offset..offset + page_size].copy_from_slice(&bytes);
        }
    }
    Ok(())
}
