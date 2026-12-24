//! Length-limited canonical Huffman codes, shared by the bzip2 and DEFLATE encoders.

/// Optimal code lengths by package-merge. A symbol of weight zero gets no code. At least two symbols need a weight, and `limit` bits must be enough to tell them all apart.
pub(crate) fn code_lengths(weights: &[u32], limit: u8) -> Vec<u8> {
    let mut symbols: Vec<_> = (0..weights.len()).filter(|&symbol| weights[symbol] != 0).collect();
    symbols.sort_by_key(|&symbol| weights[symbol]);
    // Each level holds a coin for every symbol and a package for every two items of the level before, cheapest first.
    let coins: Vec<_> = symbols.iter().map(|&symbol| (u64::from(weights[symbol]), false)).collect();
    let mut levels = vec![coins.clone()];
    for level in 1..usize::from(limit) {
        let packages = levels[level - 1].chunks_exact(2).map(|pair| (pair[0].0 + pair[1].0, true));
        let mut items: Vec<_> = coins.iter().copied().chain(packages).collect();
        items.sort();
        levels.push(items);
    }
    // Take the cheapest items of the last level, then open their packages level by level. A symbol's length is the number of its coins taken.
    let mut lengths = vec![0; weights.len()];
    let mut taken = 2 * symbols.len() - 2;
    for items in levels.iter().rev() {
        let packages = items[..taken].iter().filter(|(_, package)| *package).count();
        for &symbol in &symbols[..taken - packages] { lengths[symbol] += 1; }
        taken = 2 * packages;
    }
    lengths
}

/// Hand out codes in order of length, then symbol. A length of zero has no code.
pub(crate) fn canonical_codes(lengths: &[u8]) -> Vec<u32> {
    let mut codes = vec![0; lengths.len()];
    let mut next = 0;
    for length in 1..=lengths.iter().copied().max().unwrap_or(0) {
        next <<= 1;
        for (code, _) in codes.iter_mut().zip(lengths).filter(|(_, other)| **other == length) {
            *code = next;
            next += 1;
        }
    }
    codes
}
