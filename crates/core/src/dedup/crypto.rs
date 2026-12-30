//! 只读内容指纹与完整哈希（复用实验复核的采样与 SHA-256 方案）。
//!
//! 快速指纹：文件不大于 8 KiB 时读取全部字节；否则读取头部 4 KiB 与尾部 4 KiB。
//! 完整哈希：从偏移 0 流式 SHA-256，读取字节数计入 `full_hash_read_bytes`。
//! 本模块只使用只读句柄，不修改文件内容或时间。

use crate::storage::platform::standard_info;
use crate::{Error, Result, storage::CancelToken};
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};

/// 快速指纹读取上限（头部 + 尾部）。
pub const QUICK_SAMPLE_BYTES: u64 = 4096;
pub const QUICK_TOTAL_THRESHOLD: u64 = 8192;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuickFingerprint {
    pub hex: String,
    pub read_bytes: u64,
}

/// 计算快速指纹，返回十六进制摘要与读取字节数。
pub fn quick_fingerprint(file: &File, len: u64, cancel: &CancelToken) -> Result<QuickFingerprint> {
    cancel.check()?;
    let mut hasher = Sha256::new();
    let mut read_bytes = 0u64;
    let mut f = file;
    if len <= QUICK_TOTAL_THRESHOLD {
        f.seek(SeekFrom::Start(0))?;
        let mut buf = vec![0u8; len as usize];
        f.read_exact(&mut buf)?;
        hasher.update(&buf);
        read_bytes = len;
    } else {
        let mut head = vec![0u8; QUICK_SAMPLE_BYTES as usize];
        f.seek(SeekFrom::Start(0))?;
        f.read_exact(&mut head)?;
        f.seek(SeekFrom::End(-(QUICK_SAMPLE_BYTES as i64)))?;
        let mut tail = vec![0u8; QUICK_SAMPLE_BYTES as usize];
        f.read_exact(&mut tail)?;
        hasher.update(&head);
        read_bytes += QUICK_SAMPLE_BYTES;
        hasher.update(&tail);
        read_bytes += QUICK_SAMPLE_BYTES;
    }
    Ok(QuickFingerprint {
        hex: format!("{:x}", hasher.finalize()),
        read_bytes,
    })
}

/// 计算完整 SHA-256，返回摘要与读取字节数；同时核对长度未变化。
pub fn full_hash(file: &File, expected_len: u64, cancel: &CancelToken) -> Result<(String, u64)> {
    cancel.check()?;
    let st = standard_info(file)?;
    let actual_len = u64::try_from(st.EndOfFile)
        .map_err(|_| Error::new("VALIDATION_FAILED", "hash", "文件长度异常"))?;
    if actual_len != expected_len {
        return Err(Error::new(
            "SCANNED_FILE_CHANGED",
            "hash",
            "扫描期间文件长度发生变化",
        ));
    }
    let mut reader = file;
    reader.seek(SeekFrom::Start(0))?;
    let mut hash = Sha256::new();
    let mut buf = vec![0; 256 * 1024];
    let mut remaining = expected_len;
    while remaining > 0 {
        cancel.check()?;
        let n = remaining.min(buf.len() as u64) as usize;
        reader.read_exact(&mut buf[..n])?;
        hash.update(&buf[..n]);
        remaining -= n as u64;
    }
    let hex = format!("{:x}", hash.finalize());
    Ok((hex, expected_len))
}

pub fn hex_bytes(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push_str(&format!("{b:02x}"));
    }
    out
}
