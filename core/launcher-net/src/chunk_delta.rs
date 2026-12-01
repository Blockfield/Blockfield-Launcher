//! Deterministic ZIP-boundary chunking (`BFCH` v1) and single-range HTTP delta planning.
//!
//! Byte-for-byte compatible with `blockfield/client/scripts/packlib.py`:
//! - ZIP/JAR files are split on exact Local File Header vs compressed payload boundaries
//!   (coalescing tiny spans <8 KiB up to 64 KiB; capping large spans at 256 KiB).
//! - Non-ZIP / ZIP64 files fall back to fixed 64 KiB chunks.
//! - Each chunk is identified by `(length: u32, sha256_prefix: [u8; 16])`.
//! - When updating a large mod, we match chunks against the local old JAR, coalesce missing
//!   ranges with gap <= 128 KiB, and cap total single-range HTTP requests at <= 10 (Cloudflare R2
//!   rejects multi-range with HTTP 400 and bills each GET Range as 1 Class B op).

use sha2::Digest;
use std::collections::HashMap;
use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

pub const CHUNK_INDEX_MAGIC: &[u8; 4] = b"BFCH";
pub const CHUNK_INDEX_VERSION: u16 = 1;
pub const SMALL_SPAN_MAX: usize = 8192;
pub const MERGE_TARGET: usize = 65536;
pub const MAX_SPAN_LEN: usize = 262144;

/// Default coalescing gap (128 KiB) and max single-range requests per delta file (R2 Class B budget).
pub const DEFAULT_MAX_MERGE_GAP: u64 = 128 * 1024;
pub const DEFAULT_MAX_DELTA_RANGES: usize = 10;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChunkRecord {
    pub len: u32,
    pub hash16: [u8; 16],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileChunkSpec {
    pub file_sha256: String,
    pub file_size: u64,
    pub chunks: Vec<ChunkRecord>,
}

/// Parse a `pack-chunks.bin` (`BFCH` v1) binary index into `sha256_hex -> FileChunkSpec`.
pub fn parse_chunk_index(data: &[u8]) -> Result<HashMap<String, FileChunkSpec>, String> {
    if data.len() < 8 || &data[0..4] != CHUNK_INDEX_MAGIC {
        return Err("Invalid pack-chunks.bin magic".to_string());
    }
    let version = u16::from_le_bytes([data[4], data[5]]);
    if version != CHUNK_INDEX_VERSION {
        return Err(format!("Unsupported chunk index version: {version}"));
    }
    let file_count = u16::from_le_bytes([data[6], data[7]]) as usize;
    let mut pos = 8usize;
    let mut map = HashMap::with_capacity(file_count);
    for _ in 0..file_count {
        if pos + 44 > data.len() {
            return Err("Truncated chunk index header".to_string());
        }
        let sha_hex = crate::download::hex_digest(&data[pos..pos + 32]);
        pos += 32;
        let file_size = u64::from_le_bytes(data[pos..pos + 8].try_into().unwrap());
        pos += 8;
        let chunk_count = u32::from_le_bytes(data[pos..pos + 4].try_into().unwrap()) as usize;
        pos += 4;
        let bytes_needed = chunk_count.checked_mul(20).ok_or("Chunk index overflow")?;
        if pos + bytes_needed > data.len() {
            return Err("Truncated chunk index records".to_string());
        }
        let mut chunks = Vec::with_capacity(chunk_count);
        let mut sum: u64 = 0;
        for _ in 0..chunk_count {
            let len = u32::from_le_bytes(data[pos..pos + 4].try_into().unwrap());
            let mut hash16 = [0u8; 16];
            hash16.copy_from_slice(&data[pos + 4..pos + 20]);
            pos += 20;
            sum = sum
                .checked_add(u64::from(len))
                .ok_or("Chunk size overflow")?;
            chunks.push(ChunkRecord { len, hash16 });
        }
        if sum != file_size {
            return Err(format!(
                "Chunk index size mismatch for {sha_hex}: sum {sum} != {file_size}"
            ));
        }
        map.insert(
            sha_hex.clone(),
            FileChunkSpec {
                file_sha256: sha_hex,
                file_size,
                chunks,
            },
        );
    }
    Ok(map)
}

fn read_u16_le(data: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([data[off], data[off + 1]])
}

fn read_u32_le(data: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([data[off], data[off + 1], data[off + 2], data[off + 3]])
}

fn fixed_spans(total_len: usize) -> Vec<(usize, usize)> {
    let mut spans = Vec::with_capacity(total_len.div_ceil(MERGE_TARGET));
    let mut off = 0;
    while off < total_len {
        let ln = MERGE_TARGET.min(total_len - off);
        spans.push((off, ln));
        off += ln;
    }
    spans
}

/// Mirror of `packlib._zip_entry_spans`: splits ZIP/JAR into headers vs compressed payloads.
fn zip_entry_spans(data: &[u8]) -> Option<Vec<(usize, usize)>> {
    let total = data.len();
    if total < 22 || &data[0..4] != b"PK\x03\x04" {
        return None;
    }
    let search_start = total.saturating_sub(65557);
    let tail = &data[search_start..total];
    let mut search_end = tail.len();
    let mut found = None;
    while search_end >= 4 {
        let Some(rel_eocd) = tail[..search_end]
            .windows(4)
            .rposition(|w| w == b"PK\x05\x06")
        else {
            break;
        };
        let cand = search_start + rel_eocd;
        if cand + 22 <= total {
            let disk = read_u16_le(data, cand + 4);
            let cd_disk = read_u16_le(data, cand + 6);
            let entries_disk = read_u16_le(data, cand + 8);
            let total_entries = read_u16_le(data, cand + 10);
            let cd_size = read_u32_le(data, cand + 12) as usize;
            let cd_offset = read_u32_le(data, cand + 16) as usize;
            let comment_len = read_u16_le(data, cand + 20) as usize;

            if cand + 22 + comment_len == total
                && disk == 0
                && cd_disk == 0
                && entries_disk == total_entries
                && total_entries != 0xFFFF
                && cd_size != 0xFFFF_FFFF
                && cd_offset != 0xFFFF_FFFF
                && cd_offset
                    .checked_add(cd_size)
                    .is_some_and(|end| end <= cand)
            {
                found = Some((total_entries, cd_size, cd_offset));
                break;
            }
        }
        search_end = rel_eocd;
    }
    let (total_entries, cd_size, cd_offset) = found?;

    let cd_end = cd_offset + cd_size;
    let mut pos = cd_offset;
    let mut entries = Vec::with_capacity(total_entries as usize);
    for _ in 0..total_entries {
        if pos + 46 > cd_end || &data[pos..pos + 4] != b"PK\x01\x02" {
            return None;
        }
        let comp_size = read_u32_le(data, pos + 20) as usize;
        let nlen = read_u16_le(data, pos + 28) as usize;
        let elen = read_u16_le(data, pos + 30) as usize;
        let clen = read_u16_le(data, pos + 32) as usize;
        let lh_off = read_u32_le(data, pos + 42) as usize;
        if comp_size == 0xFFFF_FFFF || lh_off == 0xFFFF_FFFF {
            return None;
        }
        pos = pos.checked_add(46 + nlen + elen + clen)?;
        if pos > cd_end {
            return None;
        }
        entries.push((lh_off, comp_size));
    }
    entries.sort_by_key(|&(lh, _)| lh);

    let mut raw: Vec<(usize, usize)> = Vec::with_capacity(entries.len() * 2 + 1);
    let mut cur = 0usize;
    for (lh, comp_size) in entries {
        if lh < cur || lh + 30 > cd_offset || &data[lh..lh + 4] != b"PK\x03\x04" {
            return None;
        }
        let lh_nlen = read_u16_le(data, lh + 26) as usize;
        let lh_elen = read_u16_le(data, lh + 28) as usize;
        let data_start = lh.checked_add(30 + lh_nlen + lh_elen)?;
        let data_end = data_start.checked_add(comp_size)?;
        if data_end > cd_offset {
            return None;
        }
        if data_start > cur {
            raw.push((cur, data_start - cur));
        }
        if comp_size > 0 {
            raw.push((data_start, comp_size));
        }
        cur = data_end;
    }
    if cur < total {
        raw.push((cur, total - cur));
    }

    let mut merged: Vec<(usize, usize)> = Vec::new();
    let mut buf: Option<(usize, usize)> = None;
    let emit_sized = |out: &mut Vec<(usize, usize)>, mut off: usize, mut ln: usize| {
        while ln > 0 {
            let step = ln.min(MAX_SPAN_LEN);
            out.push((off, step));
            off += step;
            ln -= step;
        }
    };
    for (off, ln) in raw {
        if ln >= SMALL_SPAN_MAX {
            if let Some((bo, bl)) = buf.take() {
                merged.push((bo, bl));
            }
            emit_sized(&mut merged, off, ln);
        } else if let Some((bo, bl)) = buf {
            if bl + ln <= MERGE_TARGET && bo + bl == off {
                buf = Some((bo, bl + ln));
            } else {
                merged.push((bo, bl));
                buf = Some((off, ln));
            }
        } else {
            buf = Some((off, ln));
        }
    }
    if let Some((bo, bl)) = buf {
        merged.push((bo, bl));
    }
    Some(merged)
}

/// Compute `(offset, len, sha256_prefix_16)` for every deterministic chunk of `data`.
pub fn chunk_file_bytes(data: &[u8]) -> Vec<(u64, ChunkRecord)> {
    let spans = zip_entry_spans(data).unwrap_or_else(|| fixed_spans(data.len()));
    let mut out = Vec::with_capacity(spans.len());
    for (off, ln) in spans {
        let digest = sha2::Sha256::digest(&data[off..off + ln]);
        let mut hash16 = [0u8; 16];
        hash16.copy_from_slice(&digest[..16]);
        out.push((
            off as u64,
            ChunkRecord {
                len: ln as u32,
                hash16,
            },
        ));
    }
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeltaOp {
    /// Copy `len` bytes from `old_offset` in the local base file.
    CopyOld { old_offset: u64, len: u64 },
    /// Fill `len` bytes from the coalesced fetched range at `range_index`, offset `offset_in_range`.
    CopyFetched {
        range_index: usize,
        offset_in_range: usize,
        len: u64,
    },
}

#[derive(Debug, Clone)]
pub struct DeltaPlan {
    pub old_path: PathBuf,
    pub target_size: u64,
    /// Coalesced inclusive byte ranges `(start, end_inclusive)` to fetch via single `Range` GETs.
    pub fetch_ranges: Vec<(u64, u64)>,
    pub bytes_to_fetch: u64,
    pub bytes_reused: u64,
    pub ops: Vec<DeltaOp>,
}

/// Coalesce half-open missing spans `[start, end)` with gaps <= `max_gap` and cap count at `max_ranges`.
pub fn coalesce_ranges(missing: &[(u64, u64)], max_gap: u64, max_ranges: usize) -> Vec<(u64, u64)> {
    if missing.is_empty() {
        return Vec::new();
    }
    let mut spans: Vec<(u64, u64)> = Vec::with_capacity(missing.len());
    for &(start, end) in missing {
        if start >= end {
            continue;
        }
        if let Some(last) = spans.last_mut() {
            if start <= last.1.saturating_add(max_gap) {
                last.1 = last.1.max(end);
                continue;
            }
        }
        spans.push((start, end));
    }
    let cap = max_ranges.max(1);
    while spans.len() > cap {
        // Greedily merge the pair separated by the smallest gap.
        let mut best_idx = 0;
        let mut best_gap = u64::MAX;
        for i in 0..spans.len() - 1 {
            let gap = spans[i + 1].0.saturating_sub(spans[i].1);
            if gap < best_gap {
                best_gap = gap;
                best_idx = i;
            }
        }
        spans[best_idx].1 = spans[best_idx + 1].1;
        spans.remove(best_idx + 1);
    }
    // Convert half-open [start, end) to inclusive HTTP Range (start, end - 1).
    spans.into_iter().map(|(s, e)| (s, e - 1)).collect()
}

/// Plan a local-reuse + HTTP-Range delta from `old_path` to `target`.
/// Returns `Ok(None)` when reuse is too low (<20% savings) so the caller falls back to full download.
pub fn plan_delta(
    old_path: &Path,
    target: &FileChunkSpec,
    max_gap: u64,
    max_ranges: usize,
) -> Result<Option<DeltaPlan>, String> {
    if target.file_size == 0 || target.chunks.is_empty() {
        return Ok(None);
    }
    let old_data = fs::read(old_path)
        .map_err(|e| format!("Failed to read delta base {}: {e}", old_path.display()))?;
    let old_chunks = chunk_file_bytes(&old_data);
    let mut index: HashMap<([u8; 16], u32), u64> = HashMap::with_capacity(old_chunks.len());
    for (off, rec) in old_chunks {
        index.entry((rec.hash16, rec.len)).or_insert(off);
    }

    let mut matched: Vec<Option<u64>> = Vec::with_capacity(target.chunks.len());
    let mut raw_missing: Vec<(u64, u64)> = Vec::new();
    let mut offset = 0u64;
    for chunk in &target.chunks {
        let len = u64::from(chunk.len);
        if let Some(&old_off) = index.get(&(chunk.hash16, chunk.len)) {
            matched.push(Some(old_off));
        } else {
            matched.push(None);
            raw_missing.push((offset, offset + len));
        }
        offset += len;
    }

    if raw_missing.is_empty() {
        // 100% chunk reuse (e.g. reordered entries with identical content): 0 network bytes!
        let ops = build_ops(&target.chunks, &matched, &[]);
        return Ok(Some(DeltaPlan {
            old_path: old_path.to_path_buf(),
            target_size: target.file_size,
            fetch_ranges: Vec::new(),
            bytes_to_fetch: 0,
            bytes_reused: target.file_size,
            ops,
        }));
    }

    let fetch_ranges = coalesce_ranges(&raw_missing, max_gap, max_ranges);
    let bytes_to_fetch: u64 = fetch_ranges.iter().map(|(s, e)| e - s + 1).sum();
    // Require at least 20% bandwidth savings over full download.
    if bytes_to_fetch.saturating_mul(100) >= target.file_size.saturating_mul(80) {
        return Ok(None);
    }
    let ops = build_ops(&target.chunks, &matched, &fetch_ranges);
    let bytes_reused = target.file_size.saturating_sub(bytes_to_fetch);
    Ok(Some(DeltaPlan {
        old_path: old_path.to_path_buf(),
        target_size: target.file_size,
        fetch_ranges,
        bytes_to_fetch,
        bytes_reused,
        ops,
    }))
}

fn build_ops(
    chunks: &[ChunkRecord],
    matched: &[Option<u64>],
    fetch_ranges: &[(u64, u64)],
) -> Vec<DeltaOp> {
    let mut ops: Vec<DeltaOp> = Vec::new();
    let mut offset = 0u64;
    let mut r_idx = 0usize;
    for (chunk, old_match) in chunks.iter().zip(matched.iter()) {
        let len = u64::from(chunk.len);
        let end = offset + len;
        // Advance range cursor if we passed previous range.
        while r_idx < fetch_ranges.len() && fetch_ranges[r_idx].1 < offset {
            r_idx += 1;
        }
        // If this chunk falls inside a coalesced fetch range, take it directly from fetched bytes
        // (avoids extra seeks into old_path for tiny gap chunks we already downloaded).
        let covered_by_range = r_idx < fetch_ranges.len()
            && offset >= fetch_ranges[r_idx].0
            && end - 1 <= fetch_ranges[r_idx].1;
        if covered_by_range {
            let offset_in_range = (offset - fetch_ranges[r_idx].0) as usize;
            match ops.last_mut() {
                Some(DeltaOp::CopyFetched {
                    range_index,
                    offset_in_range: prev_off,
                    len: prev_len,
                }) if *range_index == r_idx
                    && (*prev_off as u64) + *prev_len == offset_in_range as u64 =>
                {
                    *prev_len += len;
                }
                _ => ops.push(DeltaOp::CopyFetched {
                    range_index: r_idx,
                    offset_in_range,
                    len,
                }),
            }
        } else if let Some(old_off) = *old_match {
            match ops.last_mut() {
                Some(DeltaOp::CopyOld {
                    old_offset: prev_off,
                    len: prev_len,
                }) if *prev_off + *prev_len == old_off => {
                    *prev_len += len;
                }
                _ => ops.push(DeltaOp::CopyOld {
                    old_offset: old_off,
                    len,
                }),
            }
        }
        offset = end;
    }
    ops
}

/// Assemble the target file into `dest_partial` from `plan` + fetched range buffers,
/// returning `(sha256_hex, sha512_hex)` computed inline while writing.
pub fn assemble_file(
    plan: &DeltaPlan,
    fetched: &[Vec<u8>],
    dest_partial: &Path,
) -> Result<(String, String), String> {
    if fetched.len() != plan.fetch_ranges.len() {
        return Err("Delta assembly range count mismatch".to_string());
    }
    if let Some(parent) = dest_partial.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("Failed to create {}: {e}", parent.display()))?;
    }
    let mut old_file = fs::File::open(&plan.old_path)
        .map_err(|e| format!("Failed to open delta base {}: {e}", plan.old_path.display()))?;
    let out_file = fs::File::create(dest_partial)
        .map_err(|e| format!("Failed to create {}: {e}", dest_partial.display()))?;
    let mut writer = std::io::BufWriter::with_capacity(64 * 1024, out_file);
    let mut sha256 = sha2::Sha256::new();
    let mut sha512 = sha2::Sha512::new();
    let mut copy_buf = vec![0u8; 64 * 1024];
    let mut written = 0u64;

    for op in &plan.ops {
        match *op {
            DeltaOp::CopyOld { old_offset, len } => {
                old_file
                    .seek(SeekFrom::Start(old_offset))
                    .map_err(|e| format!("Delta seek failed: {e}"))?;
                let mut left = len;
                while left > 0 {
                    let take = (left as usize).min(copy_buf.len());
                    old_file
                        .read_exact(&mut copy_buf[..take])
                        .map_err(|e| format!("Delta base read failed: {e}"))?;
                    sha256.update(&copy_buf[..take]);
                    sha512.update(&copy_buf[..take]);
                    writer
                        .write_all(&copy_buf[..take])
                        .map_err(|e| format!("Delta write failed: {e}"))?;
                    left -= take as u64;
                    written += take as u64;
                }
            }
            DeltaOp::CopyFetched {
                range_index,
                offset_in_range,
                len,
            } => {
                let slice = fetched
                    .get(range_index)
                    .and_then(|buf| buf.get(offset_in_range..offset_in_range + len as usize))
                    .ok_or_else(|| "Delta fetched slice out of bounds".to_string())?;
                sha256.update(slice);
                sha512.update(slice);
                writer
                    .write_all(slice)
                    .map_err(|e| format!("Delta write failed: {e}"))?;
                written += len;
            }
        }
    }
    writer
        .flush()
        .map_err(|e| format!("Delta flush failed: {e}"))?;
    if written != plan.target_size {
        let _ = fs::remove_file(dest_partial);
        return Err(format!(
            "Delta assembled size mismatch: expected {}, got {written}",
            plan.target_size
        ));
    }
    Ok((
        crate::download::hex_digest(&sha256.finalize()),
        crate::download::hex_digest(&sha512.finalize()),
    ))
}

/// Heuristic stem prefix for matching an older version of a mod JAR in `mods/`:
/// `"blockfield-client-2.85.1937+mc1.21.1.jar"` -> `"blockfield-client-"`.
pub fn mod_stem_prefix(filename: &str) -> Option<String> {
    let base = filename.strip_suffix(".jar")?;
    let bytes = base.as_bytes();
    for (idx, window) in bytes.windows(2).enumerate() {
        if matches!(window[0], b'-' | b'_' | b' ') && window[1].is_ascii_digit() && idx >= 3 {
            return Some(base[..=idx].to_ascii_lowercase());
        }
        if idx + 2 < bytes.len()
            && matches!(window[0], b'-' | b'_' | b' ')
            && matches!(window[1], b'v' | b'V')
            && bytes[idx + 2].is_ascii_digit()
            && idx >= 3
        {
            return Some(base[..=idx].to_ascii_lowercase());
        }
    }
    None
}

/// Locate the best existing local base JAR in `game_dir` (same parent directory, matching mod stem)
/// to serve as the delta source for `target_rel`.
pub fn find_delta_base(game_dir: &Path, target_rel: &str) -> Option<PathBuf> {
    let target_path = game_dir.join(target_rel);
    if target_path.is_file() {
        return Some(target_path);
    }
    let parent = target_path.parent()?;
    let filename = target_path.file_name()?.to_str()?;
    let stem = mod_stem_prefix(filename)?;
    let mut best: Option<(u64, PathBuf)> = None;
    for entry in fs::read_dir(parent).ok()?.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_ascii_lowercase) else {
            continue;
        };
        if name.ends_with(".jar") && name.starts_with(&stem) {
            let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
            if best.as_ref().is_none_or(|(b_sz, _)| size > *b_sz) {
                best = Some((size, path));
            }
        }
    }
    best.map(|(_, path)| path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_jar(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut buf = std::io::Cursor::new(Vec::new());
        {
            let mut zf = zip::ZipWriter::new(&mut buf);
            let opts = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated);
            for (name, bytes) in entries {
                zf.start_file(*name, opts).unwrap();
                zf.write_all(bytes).unwrap();
            }
            zf.finish().unwrap();
        }
        buf.into_inner()
    }

    fn encode_index(specs: &[FileChunkSpec]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(CHUNK_INDEX_MAGIC);
        out.extend_from_slice(&CHUNK_INDEX_VERSION.to_le_bytes());
        out.extend_from_slice(&(specs.len() as u16).to_le_bytes());
        for spec in specs {
            for chunk in spec.file_sha256.as_bytes().chunks(2) {
                let b = u8::from_str_radix(std::str::from_utf8(chunk).unwrap(), 16).unwrap();
                out.push(b);
            }
            out.extend_from_slice(&spec.file_size.to_le_bytes());
            out.extend_from_slice(&(spec.chunks.len() as u32).to_le_bytes());
            for c in &spec.chunks {
                out.extend_from_slice(&c.len.to_le_bytes());
                out.extend_from_slice(&c.hash16);
            }
        }
        out
    }

    #[test]
    fn delta_plan_and_assembly_reconstruct_jar_byte_for_byte_with_over_90_percent_reuse() {
        // Pseudo-random incompressible 48 KiB asset so deflate preserves > 8 KiB span.
        let mut state = 0x1234_5678_9abc_def0u64;
        let asset: Vec<u8> = (0..48 * 1024)
            .map(|_| {
                state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
                (state >> 33) as u8
            })
            .collect();
        let jar_v1 = make_jar(&[
            ("assets/blockfield/tex.png", &asset),
            ("com/blockfield/Main.class", b"version-1-class"),
        ]);
        let jar_v2 = make_jar(&[
            ("assets/blockfield/tex.png", &asset),
            ("com/blockfield/Main.class", b"version-2-class-updated"),
        ]);

        let tmp = tempfile::tempdir().unwrap();
        let old_path = tmp.path().join("mods/blockfield-client-2.85.1.jar");
        fs::create_dir_all(old_path.parent().unwrap()).unwrap();
        fs::write(&old_path, &jar_v1).unwrap();

        let v2_sha256 = crate::download::hex_digest(&sha2::Sha256::digest(&jar_v2));
        let v2_sha512 = crate::download::hex_digest(&sha2::Sha512::digest(&jar_v2));
        let chunks: Vec<ChunkRecord> = chunk_file_bytes(&jar_v2)
            .into_iter()
            .map(|(_, rec)| rec)
            .collect();
        let spec = FileChunkSpec {
            file_sha256: v2_sha256.clone(),
            file_size: jar_v2.len() as u64,
            chunks,
        };

        // Round-trip BFCH v1 binary parser.
        let encoded = encode_index(std::slice::from_ref(&spec));
        let parsed = parse_chunk_index(&encoded).unwrap();
        assert_eq!(parsed.get(&v2_sha256), Some(&spec));

        // Plan delta and verify >90% reuse and <= 10 ranges.
        let plan = plan_delta(
            &old_path,
            &spec,
            DEFAULT_MAX_MERGE_GAP,
            DEFAULT_MAX_DELTA_RANGES,
        )
        .unwrap()
        .expect("delta plan should trigger");
        assert!(plan.fetch_ranges.len() <= DEFAULT_MAX_DELTA_RANGES);
        assert!(
            plan.bytes_reused * 100 / plan.target_size >= 90,
            "reused {} of {}",
            plan.bytes_reused,
            plan.target_size
        );

        // Simulate HTTP Range fetches from jar_v2 and assemble.
        let fetched: Vec<Vec<u8>> = plan
            .fetch_ranges
            .iter()
            .map(|&(s, e)| jar_v2[s as usize..=e as usize].to_vec())
            .collect();
        let dest = tmp.path().join("assembled.jar.part");
        let (got_sha256, got_sha512) = assemble_file(&plan, &fetched, &dest).unwrap();
        assert_eq!(got_sha256, v2_sha256);
        assert_eq!(got_sha512, v2_sha512);
        assert_eq!(fs::read(&dest).unwrap(), jar_v2);
    }

    #[test]
    fn coalesce_ranges_respects_max_ranges_cap() {
        let missing: Vec<(u64, u64)> = (0..25).map(|i| (i * 500_000, i * 500_000 + 1000)).collect();
        let ranges = coalesce_ranges(&missing, 128 * 1024, 10);
        assert_eq!(ranges.len(), 10);
        for &(s, e) in &ranges {
            assert!(s <= e);
        }
    }

    #[test]
    fn mod_stem_prefix_matches_blockfield_and_third_party_jars() {
        assert_eq!(
            mod_stem_prefix("blockfield-client-2.85.1937+mc1.21.1.jar").as_deref(),
            Some("blockfield-client-")
        );
        assert_eq!(
            mod_stem_prefix("Elite x Quality Guns Fabric v4.2.1 - 1.21.1-bf11.jar").as_deref(),
            Some("elite x quality guns fabric ")
        );
        assert_eq!(
            mod_stem_prefix("superbwarfare-0.8.9.1-mc1.21.1-bf31.jar").as_deref(),
            Some("superbwarfare-")
        );
    }

    #[test]
    fn zip_entry_spans_handles_incomplete_eocd_and_comment_signature() {
        let mut truncated = Vec::with_capacity(256 * 1024 + 18);
        truncated.extend_from_slice(b"PK\x03\x04");
        truncated.resize(4 + 256 * 1024, 0u8);
        truncated.extend_from_slice(b"PK\x05\x06");
        truncated.extend_from_slice(&[0u8; 10]);
        assert!(zip_entry_spans(&truncated).is_none());

        // Valid ZIP with PK\x05\x06 inside its trailing comment must scan back to the real EOCD.
        let mut state = 0xCAFE_BABE_1234_5678u64;
        let payload: Vec<u8> = (0..40 * 1024)
            .map(|_| {
                state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
                (state >> 33) as u8
            })
            .collect();
        let mut zip = make_jar(&[("assets/tex.png", &payload)]);
        let comment = b"tail-PK\x05\x06-end";
        let len_pos = zip.len() - 2;
        zip[len_pos..].copy_from_slice(&(comment.len() as u16).to_le_bytes());
        zip.extend_from_slice(comment);
        let spans = zip_entry_spans(&zip).expect("must find real EOCD before comment signature");
        assert_eq!(spans.iter().map(|(_, ln)| *ln).sum::<usize>(), zip.len());
        assert!(spans.iter().any(|&(_, ln)| ln >= SMALL_SPAN_MAX));
    }
}
