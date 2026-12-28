//! Hash tables for keys that come from documents and searches.
//!
//! Whoever writes a document could otherwise choose words whose hashes are all the same, and each word would be
//! compared with all before it. So the hash starts from numbers that each process and each table makes up for
//! itself.
//!
//! The order in which such a table gives its entries is another one every time. It must not reach a file or an
//! answer: sort first. Where the hash itself is stored or decides an order, use `FxHasher`, which is always the
//! same. That one is also a little faster, for keys that nobody can choose, such as the places of documents.

use foldhash::fast::RandomState;
use std::collections::{HashMap, HashSet};
use std::hash::{BuildHasher, Hasher};

pub type KeyedMap<K, V> = HashMap<K, V, KeyedState>;
pub type KeyedSet<K> = HashSet<K, KeyedState>;
pub type KeyedState = RandomState;

/// The hash of a word for a table that keeps only that. As nobody can know it, such a table needs no hash of its
/// own that nobody can know.
#[inline]
pub(crate) fn hash_of(state: &KeyedState, word: &[u8]) -> u64 {
    let mut hasher = state.build_hasher();
    hasher.write(word);
    hasher.finish()
}

#[cfg(test)]
mod tests {
    use super::{hash_of, KeyedState};
    use std::collections::BTreeSet;

    #[test]
    fn nobody_can_know_the_hash_of_a_word() {
        for word in ["a", "leave", "reimbursement", "a word that is longer than the others here"] {
            let hashes: BTreeSet<u64> =
                (0..20).map(|_| hash_of(&KeyedState::default(), word.as_bytes())).collect();
            assert_eq!(hashes.len(), 20, "{word}");
            let state = KeyedState::default();
            assert_eq!(hash_of(&state, word.as_bytes()), hash_of(&state.clone(), word.as_bytes()));
        }
    }
}
