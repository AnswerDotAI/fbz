//! Burrows–Wheeler transform via a from-scratch SA-IS suffix array.
//!
//! bzip2 sorts the *rotations* of the block, not sentinel-terminated suffixes. We get rotation order out of a suffix sorter by running SA-IS over the doubled block `block ‖ block` and keeping the suffixes that start below `n`:
//! the first `n` characters of such a suffix are exactly the corresponding rotation, so suffix order and rotation order agree wherever the rotations differ. Where two rotations are *equal* the doubled-string order is decided by the trailing remainder, but equal rotations necessarily share the same preceding byte, so the last column — and therefore the transform — is unaffected.

/// Burrows–Wheeler transform of `block`.
///
/// Returns the last column of the sorted rotation matrix and the row index of the unrotated block (bzip2's `origPtr`).
pub fn transform(block: &[u8]) -> (Vec<u8>, usize) {
    let n = block.len();
    // Doubled block, shifted up by one so 0 can serve as the unique sentinel.
    let mut doubled = Vec::with_capacity(2 * n + 1);
    for _ in 0..2 { doubled.extend(block.iter().map(|&b| b as u32 + 1)); }
    doubled.push(0);

    let mut last = Vec::with_capacity(n);
    let mut orig_ptr = 0;
    for p in sais(&doubled, 257).into_iter().map(|suffix| suffix as usize).filter(|&suffix| suffix < n) {
        if p == 0 { orig_ptr = last.len(); }
        last.push(block[(p + n - 1) % n]);
    }
    (last, orig_ptr)
}

/// Suffix array of `s` by SA-IS. `s` must end with a unique smallest value `0`, and every value must be below `k`.
fn sais(s: &[u32], k: usize) -> Vec<u32> {
    if s.len() == 1 { return vec![0]; }
    let types = classify(s);
    let ends = bucket_ends(s, k);
    let lms: Vec<u32> = (0..s.len() as u32).filter(|&i| is_lms(&types, i as usize)).collect();

    // Starting from the LMS suffixes in any order sorts their *substrings*. Name the substrings in that order.
    let mut names = vec![0; s.len() / 2 + 1];
    let mut name = 0;
    let mut previous = None;
    for p in induce(s, &types, &ends, &lms).into_iter().map(|p| p as usize).filter(|&p| is_lms(&types, p)) {
        if previous.is_some_and(|q| !lms_substr_eq(s, &types, p, q)) { name += 1; }
        names[p / 2] = name;
        previous = Some(p);
    }

    // The names in order of position end with the sentinel's, 0, which is unique. So the suffixes of this shorter string sort the same way.
    let reduced: Vec<u32> = lms.iter().map(|&p| names[p as usize / 2]).collect();
    // Starting from the LMS suffixes in their true order sorts every suffix.
    let sorted: Vec<u32> = sais(&reduced, name as usize + 1).iter().map(|&i| lms[i as usize]).collect();
    induce(s, &types, &ends, &sorted)
}

/// `true` marks an S-type position (its suffix is smaller than the next one's).
fn classify(s: &[u32]) -> Vec<bool> {
    let mut types = vec![true; s.len()];
    for i in (0..s.len() - 1).rev() { types[i] = s[i] < s[i + 1] || s[i] == s[i + 1] && types[i + 1]; }
    types
}

/// Whether `i` is the leftmost of a run of S-type positions.
#[inline]
fn is_lms(types: &[bool], i: usize) -> bool { i > 0 && types[i] && !types[i - 1] }

/// One past the last row of the suffixes that start with each value.
fn bucket_ends(s: &[u32], k: usize) -> Vec<u32> {
    let mut ends = vec![0; k];
    for &c in s { ends[c as usize] += 1; }
    for c in 1..k { ends[c] += ends[c - 1]; }
    ends
}

/// Induced sorting: put the LMS suffixes at the ends of their buckets, in the order given. From those place the L-type suffixes left to right, then the S-type right to left.
fn induce(s: &[u32], types: &[bool], ends: &[u32], lms: &[u32]) -> Vec<u32> {
    // 0 also marks an empty row. Both mean that there's no suffix before this one to place.
    let mut sa = vec![0; s.len()];
    let mut bucket = ends.to_vec();
    for &p in lms.iter().rev() {
        let end = &mut bucket[s[p as usize] as usize];
        *end -= 1;
        sa[*end as usize] = p;
    }

    bucket[0] = 0;
    bucket[1..].copy_from_slice(&ends[..ends.len() - 1]);
    for i in 0..s.len() {
        let p = sa[i] as usize;
        if p > 0 && !types[p - 1] {
            let start = &mut bucket[s[p - 1] as usize];
            sa[*start as usize] = p as u32 - 1;
            *start += 1;
        }
    }

    bucket.copy_from_slice(ends);
    for i in (0..s.len()).rev() {
        let p = sa[i] as usize;
        if p > 0 && types[p - 1] {
            let end = &mut bucket[s[p - 1] as usize];
            *end -= 1;
            sa[*end as usize] = p as u32 - 1;
        }
    }
    sa
}

/// Compare the LMS substrings that start at `p` and `q` and run to the next LMS position. The unique sentinel makes them differ before either runs off the end.
fn lms_substr_eq(s: &[u32], types: &[bool], p: usize, q: usize) -> bool {
    let mut d = 0;
    while s[p + d] == s[q + d] && types[p + d] == types[q + d] {
        if d > 0 && is_lms(types, p + d) { return true; }
        d += 1;
    }
    false
}
