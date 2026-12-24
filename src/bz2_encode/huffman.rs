//! Grouped Huffman coding: 2–6 tables, one selector per 50 symbols.

use std::vec;
use std::vec::Vec;

use super::bitwriter::BitWriter;
use crate::{decoder::{GROUP_SIZE, move_to_front}, huffman::code_lengths};

/// The format allows 20 bits. libbz2 never writes more than 17, so other decoders are best tested with that.
const MAX_CODE_LEN: u8 = 17;

/// Refinement passes over the group→table assignment, as in libbz2.
const N_ITERS: usize = 4;

/// Choose the table count the way bzip2 does, from the symbol count.
fn group_count(n_syms: usize) -> usize { match n_syms { 0..=199 => 2, 200..=599 => 3, 600..=1199 => 4, 1200..=2399 => 5, _ => 6 } }

/// Choose a table for each group of `GROUP_SIZE` symbols, and the code lengths of each table.
pub fn build(syms: &[u16], alpha_size: usize) -> (Vec<u8>, Vec<Vec<u8>>) {
    let mut lens = initial_lengths(syms, alpha_size, group_count(syms.len()));
    for _ in 0..N_ITERS {
        // The format can't mark a symbol as unused, so every symbol needs a code and a weight.
        let mut weights = vec![vec![0u32; alpha_size]; lens.len()];
        for (group, table) in syms.chunks(GROUP_SIZE).zip(assign_selectors(syms, &lens)) { for &s in group { weights[table as usize][s as usize] += 1; } }
        for (len, weights) in lens.iter_mut().zip(&mut weights) {
            for weight in weights.iter_mut() { *weight = (*weight).max(1); }
            *len = code_lengths(weights, MAX_CODE_LEN);
        }
    }
    // One last assignment against the final code lengths. It can only shrink the output.
    (assign_selectors(syms, &lens), lens)
}

/// Pick, for each group of symbols, the table that codes it in fewest bits.
fn assign_selectors(syms: &[u16], lens: &[Vec<u8>]) -> Vec<u8> {
    let cost = |group: &[u16], table: usize| group.iter().map(|&s| u32::from(lens[table][s as usize])).sum::<u32>();
    syms.chunks(GROUP_SIZE).map(|group| (0..lens.len()).min_by_key(|&table| cost(group, table)).unwrap() as u8).collect()
}

/// Seed the tables by splitting the alphabet into runs of roughly equal total frequency — libbz2's starting point, which the refinement passes then move.
fn initial_lengths(syms: &[u16], alpha_size: usize, n_groups: usize) -> Vec<Vec<u8>> {
    let mut freq = vec![0u32; alpha_size];
    for &s in syms { freq[s as usize] += 1; }

    let mut lens = vec![vec![0u8; alpha_size]; n_groups];
    let mut remaining: u32 = syms.len() as u32;
    let mut gs: usize = 0;
    let mut n_part = n_groups;

    while n_part > 0 {
        let target = remaining / n_part as u32;
        // `ge` is an inclusive upper bound that starts just below `gs`, so an
        // empty slice is representable.
        let mut ge: isize = gs as isize - 1;
        let mut acc: u32 = 0;
        while acc < target && ge < alpha_size as isize - 1 {
            ge += 1;
            acc += freq[ge as usize];
        }
        if ge > gs as isize && n_part != n_groups && n_part != 1 && (n_groups - n_part) % 2 == 1 {
            acc -= freq[ge as usize];
            ge -= 1;
        }
        for (v, slot) in lens[n_part - 1].iter_mut().enumerate() { *slot = if v as isize >= gs as isize && v as isize <= ge { 1 } else { 15 }; }
        n_part -= 1;
        gs = (ge + 1) as usize;
        remaining -= acc;
    }

    lens
}

/// Emit the selector list, move-to-front coded over the table indices and then written in unary.
pub fn write_selectors(w: &mut BitWriter, selectors: &[u8], n_groups: usize) {
    let mut recent: Vec<u8> = (0..n_groups as u8).collect();
    for sel in selectors {
        let index = recent.iter().position(|table| table == sel).unwrap();
        for _ in 0..index { w.write_bit(1); }
        w.write_bit(0);
        move_to_front(&mut recent, index);
    }
}

/// Emit each table's code lengths as a delta walk from the previous length.
pub fn write_tables(w: &mut BitWriter, lens: &[Vec<u8>]) {
    for table in lens {
        let mut curr = table[0] as i32;
        w.write_bits(5, curr as u32);
        for &len in table {
            let target = len as i32;
            while curr < target {
                w.write_bits(2, 0b10); // "1 then 0" -> increment
                curr += 1;
            }
            while curr > target {
                w.write_bits(2, 0b11); // "1 then 1" -> decrement
                curr -= 1;
            }
            w.write_bit(0);
        }
    }
}
