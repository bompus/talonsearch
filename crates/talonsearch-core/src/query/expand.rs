use crate::analyzer::{damerau_levenshtein_bounded, Analyzer};
use crate::dict::{pack_gram_key, InfixDict};
use crate::doc::FieldMask;
use crate::segment::MmapSegment;

pub(super) fn resolve_prefix_tids(
    seg: &MmapSegment,
    prefix: &str,
    field_mask: FieldMask,
) -> Vec<u32> {
    if prefix.is_empty() {
        return Vec::new();
    }
    let infix = seg.infix();
    let mut sids = Vec::with_capacity(64);
    infix.surfaces.collect_prefix_ids(prefix.as_bytes(), 4096, &mut sids);
    let tc_only = field_mask.is_title_or_code();
    let mut tids = Vec::with_capacity(sids.len());
    for sid in sids {
        if tc_only && !infix.surface_in_title_code(sid) {
            continue;
        }
        tids.push(infix.surface_term_id(sid));
    }
    tids.sort_unstable();
    tids.dedup();
    tids
}

/// Returns true iff `prefix` can be the start of some string within OSA distance `max_dist` of `target`.
#[inline]
pub(super) fn prefix_within_osa(prefix: &[u8], target: &[u8], max_dist: usize) -> bool {
    let m = prefix.len();
    if m <= max_dist {
        return true;
    }
    let tlen = target.len().min(m + max_dist).min(63);
    let mut prev2 = [0u8; 64];
    let mut prev1 = [0u8; 64];
    let mut curr = [0u8; 64];
    let md = max_dist as u8;
    for (j, slot) in prev1.iter_mut().enumerate().take(tlen + 1) {
        *slot = j.min(255) as u8;
    }
    for i in 1..=m {
        curr[0] = i.min(255) as u8;
        let mut row_min = curr[0];
        for j in 1..=tlen {
            let cost = u8::from(prefix[i - 1] != target[j - 1]);
            let mut v = (prev1[j].saturating_add(1))
                .min(curr[j - 1].saturating_add(1))
                .min(prev1[j - 1].saturating_add(cost));
            if i > 1 && j > 1 && prefix[i - 1] == target[j - 2] && prefix[i - 2] == target[j - 1] {
                v = v.min(prev2[j - 2].saturating_add(1));
            }
            curr[j] = v;
            if v < row_min {
                row_min = v;
            }
        }
        if row_min > md {
            return false;
        }
        prev2[..=tlen].copy_from_slice(&prev1[..=tlen]);
        prev1[..=tlen].copy_from_slice(&curr[..=tlen]);
    }
    true
}

/// `str::contains` prepares a search first, which takes longer than comparing a single word.
#[inline]
fn contains(word: &[u8], needle: &[u8]) -> bool {
    let (first, rest) = (needle[0], &needle[1..]);
    word.len() >= needle.len()
        && word[..=word.len() - needle.len()]
            .iter()
            .enumerate()
            .any(|(i, &b)| b == first && word[i + 1..].starts_with(rest))
}

pub(super) fn resolve_infix_tids(
    seg: &MmapSegment,
    needle: &str,
    field_mask: FieldMask,
) -> Vec<u32> {
    let mut tids: Vec<u32> = Vec::new();
    if needle.len() < 2 {
        return tids;
    }

    let infix = seg.infix();
    let title_code = field_mask.is_title_or_code();
    if needle.is_ascii() && infix.surfaces.block_count() >= 64 {
        let nb = needle.as_bytes();
        let width = nb.len().min(3);
        let grams = infix.block_grams(width, title_code);
        let mut raw_lists: Vec<&[u8]> = Vec::with_capacity(nb.len() - width + 1);
        for start in 0..=nb.len() - width {
            let gk = pack_gram_key(&nb[start..start + width]);
            if let Some(blks) = grams.lookup_block_bytes(gk) {
                raw_lists.push(blks);
            } else {
                return tids;
            }
        }
        raw_lists.sort_unstable_by_key(|l| l.len());
        let mut cand_blocks = Vec::new();
        InfixDict::decode_gram_slice(raw_lists[0], &mut cand_blocks);
        if cand_blocks.len() > 8 && raw_lists.len() > 1 {
            let mut scratch = Vec::new();
            for raw in &raw_lists[1..] {
                InfixDict::decode_gram_slice(raw, &mut scratch);
                cand_blocks.retain(|blk| scratch.binary_search(blk).is_ok());
                if cand_blocks.len() <= 4 {
                    break;
                }
            }
        }
        let nb_len = needle.len();
        for blk in cand_blocks {
            let b = blk as usize;
            infix.surfaces.for_each_bytes_in_blocks(b, b + 1, nb_len, usize::MAX, |sid, s| {
                if (!title_code || infix.surface_in_title_code(sid))
                    && contains(s, needle.as_bytes())
                {
                    tids.push(infix.surface_term_id(sid));
                }
            });
        }
    } else {
        let nb_len = needle.len();
        infix.surfaces.for_each_bytes_in_blocks(
            0,
            infix.surfaces.block_count(),
            nb_len,
            usize::MAX,
            |sid, s| {
                if (!title_code || infix.surface_in_title_code(sid))
                    && contains(s, needle.as_bytes())
                {
                    tids.push(infix.surface_term_id(sid));
                }
            },
        );
    }
    tids.sort_unstable();
    tids.dedup();
    tids
}

fn probe_dist1_byte0(
    infix: &InfixDict,
    wanted: impl Fn(u32) -> bool,
    bytes: &[u8],
    sub_buf: &mut [u8],
    ins_buf: &mut [u8],
    tids: &mut Vec<u32>,
) {
    let blen = bytes.len();
    if blen >= 2 {
        if let Some(sid) = infix.surfaces.lookup(&bytes[1..]).filter(|&s| wanted(s)) {
            tids.push(infix.surface_term_id(sid));
        }
        if bytes[0] != bytes[1] {
            sub_buf[0] = bytes[1];
            sub_buf[1] = bytes[0];
            sub_buf[2..blen].copy_from_slice(&bytes[2..]);
            if let Some(sid) = infix.surfaces.lookup(&sub_buf[..blen]).filter(|&s| wanted(s)) {
                tids.push(infix.surface_term_id(sid));
            }
        }
    }
    sub_buf[1..blen].copy_from_slice(&bytes[1..]);
    ins_buf[1..=blen].copy_from_slice(bytes);
    let fb = &infix.surfaces.first_byte_blocks;
    for c in (b'a'..=b'z').chain(b'0'..=b'9') {
        let (s, e) = fb[c as usize];
        if s >= e {
            continue;
        }
        if c != bytes[0] {
            sub_buf[0] = c;
            if let Some(sid) = infix.surfaces.lookup(&sub_buf[..blen]).filter(|&s| wanted(s)) {
                tids.push(infix.surface_term_id(sid));
            }
        }
        ins_buf[0] = c;
        if let Some(sid) = infix.surfaces.lookup(&ins_buf[..=blen]).filter(|&s| wanted(s)) {
            tids.push(infix.surface_term_id(sid));
        }
    }
}

pub(super) fn resolve_fuzzy_tids(
    seg: &MmapSegment,
    analyzer: Analyzer,
    lower: &str,
    max_dist: u8,
    field_mask: FieldMask,
) -> Vec<u32> {
    let max_dist = max_dist.min(2);
    let mut tids: Vec<u32> = Vec::new();

    analyzer.with_stem_lower(lower, |stem| {
        if let Some((tid, _)) = seg.dict.lookup_term(stem) {
            tids.push(tid);
        }
    });

    let infix = seg.infix();
    let wanted = |sid: u32| !field_mask.is_title_or_code() || infix.surface_in_title_code(sid);
    if infix.surfaces.is_empty() {
        return tids;
    }

    let min_l = lower.len().saturating_sub(max_dist as usize);
    let max_l = lower.len() + max_dist as usize;
    let bytes = lower.as_bytes();

    if max_dist == 1 && !bytes.is_empty() && lower.is_ascii() && infix.surfaces.len() >= 1024 {
        // Exact first-byte bucket with L2-resident 8-byte common-prefix OSA pruning (zero
        // `self.data` dereferences on skipped blocks) + stack-allocated byte-0 probes skipping
        // absent first bytes in O(1).
        let (b_lo, b_hi) = infix.surfaces.block_range_for_first_byte(bytes[0]);
        for blk in b_lo..b_hi {
            if !infix.surfaces.block_len_overlaps(blk, min_l, max_l) {
                continue;
            }
            let (cp_buf, cp_len) = infix.surfaces.block_common_prefix_fast(blk);
            if cp_len >= 2 && !prefix_within_osa(&cp_buf[..cp_len], bytes, 1) {
                continue;
            }
            infix.surfaces.for_each_in_blocks(blk, blk + 1, min_l, max_l, |sid, surf| {
                if damerau_levenshtein_bounded(lower, surf, 1).is_some() && wanted(sid) {
                    tids.push(infix.surface_term_id(sid));
                }
            });
        }

        if bytes.len() <= 63 {
            let mut sub_buf = [0u8; 64];
            let mut ins_buf = [0u8; 64];
            probe_dist1_byte0(infix, wanted, bytes, &mut sub_buf, &mut ins_buf, &mut tids);
        } else {
            let mut sub_buf = vec![0u8; bytes.len()];
            let mut ins_buf = vec![0u8; bytes.len() + 1];
            probe_dist1_byte0(infix, wanted, bytes, &mut sub_buf, &mut ins_buf, &mut tids);
        }
    } else if lower.is_ascii() && infix.surfaces.block_count() >= 64 {
        // Exact block-level common-prefix OSA pruning for d=2 and short d=1: skips >99% of blocks
        // without decompressing them and without extra RAM.
        let md = max_dist as usize;
        let nb = infix.surfaces.block_count();
        for blk in 0..nb {
            if !infix.surfaces.block_len_overlaps(blk, min_l, max_l) {
                continue;
            }
            let (cp_buf, cp_len) = infix.surfaces.block_common_prefix_fast(blk);
            if cp_len > 0 && !prefix_within_osa(&cp_buf[..cp_len], bytes, md) {
                continue;
            }
            infix.surfaces.for_each_in_blocks(blk, blk + 1, min_l, max_l, |sid, surf| {
                if damerau_levenshtein_bounded(lower, surf, max_dist).is_some() && wanted(sid) {
                    tids.push(infix.surface_term_id(sid));
                }
            });
        }
    } else {
        infix.surfaces.for_each_in_blocks(
            0,
            infix.surfaces.block_count(),
            min_l,
            max_l,
            |sid, surf| {
                if damerau_levenshtein_bounded(lower, surf, max_dist).is_some() && wanted(sid) {
                    tids.push(infix.surface_term_id(sid));
                }
            },
        );
    }
    tids.sort_unstable();
    tids.dedup();
    tids
}
