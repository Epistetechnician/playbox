//! RFC 9162 / RFC 6962 Merkle tree custody proofs over SHA-256.
//!
//! Leaf hash = SHA-256(0x00 || leaf_bytes); node = SHA-256(0x01 || left || right).
//! `leaf_hash_digest` accepts the digest already committed by a hash-chained ledger.

use crate::canonical::sha256_bytes;
use serde_json::Value;

pub type Hash = [u8; 32];
pub const EMPTY_ROOT: Hash = sha256_empty();
const fn sha256_empty() -> Hash {
    // SHA-256 of the empty string, fixed so an empty tree is well-defined.
    [
        0xe3, 0xb0, 0xc4, 0x42, 0x98, 0xfc, 0x1c, 0x14, 0x9a, 0xfb, 0xf4, 0xc8, 0x99, 0x6f, 0xb9,
        0x24, 0x27, 0xae, 0x41, 0xe4, 0x64, 0x9b, 0x93, 0x4c, 0xa4, 0x95, 0x99, 0x1b, 0x78, 0x52,
        0xb8, 0x55,
    ]
}

fn node(left: &Hash, right: &Hash) -> Hash {
    let mut bytes = Vec::with_capacity(65);
    bytes.push(1);
    bytes.extend_from_slice(left);
    bytes.extend_from_slice(right);
    sha256_bytes(&bytes)
}

pub fn leaf_hash(leaf: &[u8]) -> Hash {
    let mut bytes = Vec::with_capacity(1 + leaf.len());
    bytes.push(0);
    bytes.extend_from_slice(leaf);
    sha256_bytes(&bytes)
}

pub fn leaf_hash_digest(entry_digest: &Hash) -> Hash {
    leaf_hash(entry_digest)
}

fn split(n: usize) -> usize {
    debug_assert!(n >= 2);
    let mut k = 1;
    while k * 2 < n {
        k *= 2;
    }
    k
}

pub fn root(leaves: &[Hash]) -> Hash {
    match leaves.len() {
        0 => EMPTY_ROOT,
        1 => leaves[0],
        n => {
            let k = split(n);
            node(&root(&leaves[..k]), &root(&leaves[k..]))
        }
    }
}

pub fn inclusion_proof(index: usize, leaves: &[Hash]) -> Option<Vec<Hash>> {
    let n = leaves.len();
    if index >= n {
        return None;
    }
    if n == 1 {
        return Some(Vec::new());
    }
    let k = split(n);
    if index < k {
        let mut p = inclusion_proof(index, &leaves[..k])?;
        p.push(root(&leaves[k..]));
        Some(p)
    } else {
        let mut p = inclusion_proof(index - k, &leaves[k..])?;
        p.push(root(&leaves[..k]));
        Some(p)
    }
}

pub fn verify_inclusion(
    index: u64,
    size: u64,
    leaf: &Hash,
    proof: &[Hash],
    expected_root: &Hash,
) -> bool {
    if index >= size {
        return false;
    }
    let (mut fnum, mut snum) = (index, size - 1);
    let mut r = *leaf;
    for p in proof {
        if snum == 0 {
            return false;
        }
        if fnum & 1 == 1 || fnum == snum {
            r = node(p, &r);
            while fnum & 1 == 0 && fnum != 0 {
                fnum >>= 1;
                snum >>= 1;
            }
        } else {
            r = node(&r, p);
        }
        fnum >>= 1;
        snum >>= 1;
    }
    snum == 0 && &r == expected_root
}

fn subproof(m: usize, leaves: &[Hash], complete: bool) -> Vec<Hash> {
    let n = leaves.len();
    if m == n {
        return if complete { vec![] } else { vec![root(leaves)] };
    }
    let k = split(n);
    if m <= k {
        let mut p = subproof(m, &leaves[..k], complete);
        p.push(root(&leaves[k..]));
        p
    } else {
        let mut p = subproof(m - k, &leaves[k..], false);
        p.push(root(&leaves[..k]));
        p
    }
}

pub fn consistency_proof(first: usize, leaves: &[Hash]) -> Option<Vec<Hash>> {
    let n = leaves.len();
    if first > n {
        return None;
    }
    if first == 0 || first == n {
        return Some(Vec::new());
    }
    Some(subproof(first, leaves, true))
}

pub fn verify_consistency(
    first: u64,
    second: u64,
    first_root: &Hash,
    second_root: &Hash,
    proof: &[Hash],
) -> bool {
    if second < first {
        return false;
    }
    if first == second {
        if first == 0 {
            return proof.is_empty() && first_root == &EMPTY_ROOT && second_root == &EMPTY_ROOT;
        }
        return proof.is_empty() && first_root == second_root;
    }
    if first == 0 {
        return proof.is_empty() && first_root == &EMPTY_ROOT;
    }
    let mut proof = proof.to_vec();
    if first & (first - 1) == 0 {
        proof.insert(0, *first_root);
    }
    if proof.is_empty() {
        return false;
    }
    let (mut fnum, mut snum) = (first - 1, second - 1);
    while fnum & 1 == 1 {
        fnum >>= 1;
        snum >>= 1;
    }
    let mut fr = proof[0];
    let mut sr = proof[0];
    for c in &proof[1..] {
        if snum == 0 {
            return false;
        }
        if fnum & 1 == 1 || fnum == snum {
            fr = node(c, &fr);
            sr = node(c, &sr);
            while fnum & 1 == 0 && fnum != 0 {
                fnum >>= 1;
                snum >>= 1;
            }
        } else {
            sr = node(&sr, c);
        }
        fnum >>= 1;
        snum >>= 1;
    }
    snum == 0 && &fr == first_root && &sr == second_root
}

pub fn hashes_from_json_hex(value: &Value) -> Option<Vec<Hash>> {
    let items = value.as_array()?;
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let s = item.as_str()?;
        if s.len() != 64 {
            return None;
        }
        let bytes = crate::unhex::<32>(s).ok()?;
        out.push(bytes);
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn leaves(n: usize) -> Vec<Hash> {
        (0..n)
            .map(|i| leaf_hash(&(i as u64).to_be_bytes()))
            .collect()
    }

    #[test]
    fn inclusion_proofs_verify_and_tampering_fails() {
        for n in 1..18 {
            let xs = leaves(n);
            let r = root(&xs);
            for i in 0..n {
                let p = inclusion_proof(i, &xs).unwrap();
                assert!(
                    verify_inclusion(i as u64, n as u64, &xs[i], &p, &r),
                    "{n}/{i}"
                );
                if n > 1 {
                    assert!(!verify_inclusion(
                        i as u64,
                        n as u64,
                        &xs[(i + 1) % n],
                        &p,
                        &r
                    ));
                }
            }
        }
    }

    #[test]
    fn consistency_proofs_verify_and_fork_fails() {
        for n in 2..18 {
            let xs = leaves(n);
            for m in 1..n {
                let p = consistency_proof(m, &xs).unwrap();
                assert!(verify_consistency(
                    m as u64,
                    n as u64,
                    &root(&xs[..m]),
                    &root(&xs),
                    &p
                ));
                let mut fork = xs[..m].to_vec();
                fork[0][0] ^= 1;
                assert!(!verify_consistency(
                    m as u64,
                    n as u64,
                    &root(&fork),
                    &root(&xs),
                    &p
                ));
            }
        }
    }

    #[test]
    fn empty_and_singleton_roots_match_rfc_shape() {
        assert_eq!(root(&[]), EMPTY_ROOT);
        let x = leaf_hash(b"x");
        assert_eq!(root(&[x]), x);
    }
}
