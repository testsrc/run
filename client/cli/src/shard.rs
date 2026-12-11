//! `--shard i/n`: one job's share of a run. Every case belongs to exactly one of the n shards, by its id alone, so the
//! same selection gives the same split on every machine and every day, whatever else is in the catalog.
//!
//! The rule, short enough to redo in any language: take the SHA-256 of the case id (UTF-8 bytes) as one 256-bit
//! number, divide by n, and the remainder r puts the case in shard r + 1. In Python: `int(sha256(id).hexdigest(), 16)
//! % n + 1`. The split is by count, not by length: the long files are held back by every run (api::LONG_SECS), so
//! what is left is similar enough that the hash alone keeps shards within a few percent of each other.

use sha2::{Digest, Sha256};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Shard {
    /// 1-based
    pub i: u32,
    pub n: u32,
}

impl std::fmt::Display for Shard {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "{}/{}", self.i, self.n)
    }
}

/// "2/10": the second of ten. 1 <= i <= n.
pub fn parse(s: &str) -> Result<Shard, String> {
    let bad = || format!("--shard is i/n, like 2/10 (the second of ten shards), not {s:?}");
    if s.contains('+') {
        return Err(bad());
    }
    let (i, n) = s.trim().split_once('/').ok_or_else(bad)?;
    let (i, n): (u32, u32) = (i.trim().parse().map_err(|_| bad())?, n.trim().parse().map_err(|_| bad())?);
    if n == 0 || i == 0 || i > n {
        return Err(format!("--shard {s}: the shard number counts from 1 and can't be more than the number of shards ({n})"));
    }
    Ok(Shard { i, n })
}

/// The id's SHA-256 as a 256-bit number, mod n (0-based): int(sha256(id).hexdigest(), 16) % n
pub fn bucket(id: &str, n: u32) -> u32 {
    let n = n as u64;
    Sha256::digest(id.as_bytes()).iter().fold(0u64, |r, &b| (r * 256 + b as u64) % n) as u32
}

impl Shard {
    pub fn owns(&self, id: &str) -> bool {
        bucket(id, self.n) + 1 == self.i
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_i_over_n() {
        assert_eq!(parse("2/10"), Ok(Shard { i: 2, n: 10 }));
        assert_eq!(parse(" 1 / 1 "), Ok(Shard { i: 1, n: 1 }));
        assert_eq!(parse("10/10").unwrap().to_string(), "10/10");
        for bad in ["", "3", "0/4", "5/4", "1/0", "a/b", "1/2/3", "-1/4", "2/", "+1/4", "1/+4"] {
            assert!(parse(bad).is_err(), "{bad}");
        }
        assert!(parse("5/4").unwrap_err().contains("can't be more than the number of shards (4)"));
    }

    #[test]
    fn the_bucket_is_the_hash_as_a_number_mod_n() {
        // sha256("abc") = ba7816bf...15ad; the expected values come from python3: int(hexdigest, 16) % n
        assert_eq!(bucket("abc", 2), EXPECT_ABC[0]);
        assert_eq!(bucket("abc", 10), EXPECT_ABC[1]);
        assert_eq!(bucket("abc", 7), EXPECT_ABC[2]);
        assert_eq!(bucket("abc", 1), 0);
        assert_eq!(bucket("codec/h264-aac.mp4", 4), bucket("codec/h264-aac.mp4", 4), "the same every time");
    }

    // int(sha256(b"abc").hexdigest(), 16) % n for n = 2, 10, 7
    const EXPECT_ABC: [u32; 3] = [1, 5, 5];

    #[test]
    fn every_case_is_in_exactly_one_shard() {
        let ids: Vec<String> = (0..500).map(|i| format!("group-{}/case-{i}.mp4", i % 7)).collect();
        for n in [1, 2, 3, 10, 64] {
            let mut seen = vec![0usize; ids.len()];
            for i in 1..=n {
                let s = Shard { i, n };
                for (k, id) in ids.iter().enumerate() {
                    if s.owns(id) {
                        seen[k] += 1;
                    }
                }
            }
            assert!(seen.iter().all(|&c| c == 1), "n = {n}");
        }
    }

    #[test]
    fn shards_are_balanced() {
        let ids: Vec<String> = (0..9800).map(|i| format!("damage/truncated-{i}-of-{}.mp4", i % 13)).collect();
        for n in [4u32, 10, 20] {
            let mut size = vec![0usize; n as usize];
            for id in &ids {
                size[bucket(id, n) as usize] += 1;
            }
            let mean = ids.len() as f64 / n as f64;
            let worst = *size.iter().max().unwrap() as f64 / mean;
            assert!(worst < 1.1, "n = {n}: the largest shard is {worst:.3} of the mean");
        }
    }
}
