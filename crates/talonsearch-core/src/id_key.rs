//! The number that a text ID has in an index.
//!
//! It is a SipHash-1-3 of the text, with a key that each index makes up for itself. Without a key, someone who
//! chooses IDs could find one with the number of another, whose document could then not be written.
//!
//! The key is in `manifest.json` and nowhere else: not in the settings, an answer, a log or an error.

use serde::{de::Error, Deserialize, Deserializer, Serialize, Serializer};
use std::fmt;
use std::hash::{BuildHasher, RandomState};

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct IdKey([u64; 2]);

impl IdKey {
    /// Gives texts of one length the same number, as chance could.
    #[cfg(test)]
    pub(crate) const BY_LENGTH: Self = Self([0; 2]);

    /// A new one. The system gives random numbers for it, but not to WebAssembly in a browser, whose index
    /// holds only what that page gives it.
    pub fn random() -> Self {
        Self([0, 1].map(|half: u8| RandomState::new().hash_one(half)))
    }

    /// The number of a text ID.
    #[inline]
    pub fn number_of(&self, id: &str) -> u64 {
        #[cfg(test)]
        if *self == Self::BY_LENGTH {
            return id.len() as u64;
        }
        siphash_1_3(self.0, id.as_bytes())
    }
}

/// Says nothing of the key, as this can reach a log.
impl fmt::Debug for IdKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("IdKey(..)")
    }
}

impl Serialize for IdKey {
    fn serialize<S: Serializer>(&self, to: S) -> Result<S::Ok, S::Error> {
        to.collect_str(&format_args!("{:016x}{:016x}", self.0[0], self.0[1]))
    }
}

impl<'de> Deserialize<'de> for IdKey {
    fn deserialize<D: Deserializer<'de>>(from: D) -> Result<Self, D::Error> {
        // The error must not have the text.
        let wrong = || D::Error::custom("`id_key` is not 32 digits from 0 to f");
        let text = serde_json::Value::deserialize(from)?;
        let text = text.as_str().ok_or_else(wrong)?.as_bytes();
        let digit = |c: u8| char::from(c).to_digit(16).map(u64::from).ok_or_else(wrong);
        let half = |part: &[u8]| part.iter().try_fold(0, |n, &c| Ok(n << 4 | digit(c)?));
        let (first, last) = text.split_first_chunk::<16>().ok_or_else(wrong)?;
        let last: &[u8; 16] = last.try_into().map_err(|_| wrong())?;
        Ok(Self([half(first)?, half(last)?]))
    }
}

/// Ours, because the numbers are stored, and Rust does not promise that its own hash stays the same.
fn siphash_1_3(key: [u64; 2], data: &[u8]) -> u64 {
    let mut v = [
        key[0] ^ 0x736f_6d65_7073_6575,
        key[1] ^ 0x646f_7261_6e64_6f6d,
        key[0] ^ 0x6c79_6765_6e65_7261,
        key[1] ^ 0x7465_6462_7974_6573,
    ];
    let round = |v: &mut [u64; 4]| {
        v[0] = v[0].wrapping_add(v[1]);
        v[2] = v[2].wrapping_add(v[3]);
        v[1] = v[1].rotate_left(13) ^ v[0];
        v[3] = v[3].rotate_left(16) ^ v[2];
        v[0] = v[0].rotate_left(32);
        v[2] = v[2].wrapping_add(v[1]);
        v[0] = v[0].wrapping_add(v[3]);
        v[1] = v[1].rotate_left(17) ^ v[2];
        v[3] = v[3].rotate_left(21) ^ v[0];
        v[2] = v[2].rotate_left(32);
    };
    let (words, rest) = data.as_chunks::<8>();
    let mut last = [0; 8];
    last[..rest.len()].copy_from_slice(rest);
    // The lowest byte of the length.
    last[7] = data.len() as u8;
    for word in words.iter().chain([&last]) {
        let word = u64::from_le_bytes(*word);
        v[3] ^= word;
        round(&mut v);
        v[0] ^= word;
    }
    v[2] ^= 0xff;
    (0..3).for_each(|_| round(&mut v));
    v[0] ^ v[1] ^ v[2] ^ v[3]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::segment::{build_segment_from_docs, MmapSegment};
    use crate::{DocInput, DocMapper, IndexSchema, StoredDocs, TalonEngine};
    use serde_json::json;
    use std::path::{Path, PathBuf};
    use std::{fs, io};

    struct Dir(PathBuf);

    impl Dir {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("talon_key_{name}_{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn schema() -> IndexSchema {
        let fields = json!({ "fields": { "id": "text_id", "title": "title" } });
        serde_json::from_value(fields).unwrap()
    }

    fn docs(eng: &TalonEngine, ids: &[&str]) -> Vec<DocInput> {
        let docs: Vec<_> = ids.iter().map(|id| json!({ "id": id, "title": "mug" })).collect();
        eng.mapper().parse_docs(json!(docs).to_string().as_bytes()).unwrap()
    }

    fn number(eng: &TalonEngine, id: &str) -> u64 {
        eng.mapper().parse_id(&id.into()).unwrap().0
    }

    fn key_in(root: &Path) -> serde_json::Value {
        let manifest = fs::read(root.join("manifest.json")).unwrap();
        serde_json::from_slice::<serde_json::Value>(&manifest).unwrap()["id_key"].clone()
    }

    #[test]
    fn an_index_keeps_its_own_key() {
        let dir = Dir::new("keeps");
        let root = dir.0.join("a");
        let eng = TalonEngine::create_empty(&root, schema()).unwrap();
        let (key, first) = (key_in(&root), number(&eng, "x-1"));
        let other = TalonEngine::create_empty(&dir.0.join("b"), schema()).unwrap();
        assert_ne!(number(&other, "x-1"), first);
        for ids in [["x-1", "x-2"], ["x-2", "x-3"]] {
            eng.upsert(docs(&eng, &ids)).unwrap();
            eng.flush_l0(1).unwrap();
        }
        eng.compact(1).unwrap();
        drop(eng);
        let eng = TalonEngine::open(&root).unwrap();
        let live = TalonEngine::open_read_only_live(&root).unwrap();
        assert_eq!((key_in(&root), number(&eng, "x-1"), number(&live, "x-1")), (key, first, first));
        assert_eq!(live.get_doc(first).unwrap().unwrap().key, "x-1");
        // Numbers that are IDs need none.
        let plain = dir.0.join("plain");
        drop(TalonEngine::create_empty(&plain, IndexSchema::default()).unwrap());
        assert!(key_in(&plain).is_null());
        assert!(!format!("{eng:?}{:?}", eng.mapper()).contains(key_in(&root).as_str().unwrap()));
        assert!(!fs::read_to_string(root.join("schema.json")).unwrap().contains("key"));
    }

    /// A build from documents in memory, which a flush is too, has nobody before it who looks.
    #[test]
    fn a_segment_loses_no_text_id_to_another_with_its_number() {
        let dir = Dir::new("lost");
        let doc = |key: &str, title: &str| DocInput {
            id: 7,
            key: key.into(),
            title: title.into(),
            ..DocInput::default()
        };
        let build = |name: &str, docs: &[DocInput]| {
            build_segment_from_docs(docs, &dir.0.join(name), &schema(), 1)
        };
        let both = [doc("x-1", "old"), doc("x-2", "mug"), doc("x-1", "new")];
        let e = build("both", &both).unwrap_err().to_string();
        assert!(e.contains("has the same hash"), "{e}");
        let again = [doc("x-1", "old"), doc("x-1", "older"), doc("x-1", "new")];
        assert_eq!(build("again", &again).unwrap().doc_count, 1);
        let kept = MmapSegment::open(&dir.0.join("again")).unwrap();
        assert_eq!(kept.get_doc_by_internal_id(0).unwrap().title, "new");
    }

    #[test]
    fn a_build_from_documents_numbers_them_by_their_text() {
        let dir = Dir::new("numbered");
        let doc = |key: &str, title: &str| DocInput {
            key: key.into(),
            title: title.into(),
            ..DocInput::default()
        };
        let docs = [doc("x-1", "old"), doc("x-2", "mug"), doc("x-1", "new")];
        let (eng, meta) =
            TalonEngine::build_from_docs_with_schema(&docs, &dir.0.join("ix"), schema(), 1)
                .unwrap();
        assert_eq!(meta.doc_count, 2);
        for (key, title) in [("x-1", "new"), ("x-2", "mug")] {
            let id = number(&eng, key);
            let kept = eng.get_doc(id).unwrap().unwrap();
            assert_eq!((kept.id, &*kept.key, &*kept.title), (id, key, title));
        }
    }

    #[test]
    fn a_successor_takes_over_the_key_that_it_can_read() {
        let dir = Dir::new("successor");
        let old = dir.0.join("old");
        let id = number(&TalonEngine::create_empty(&old, schema()).unwrap(), "x-1");
        let next = |name: &str| {
            let eng = TalonEngine::create_successor(&dir.0.join(name), schema(), &old).unwrap();
            number(&eng, "x-1")
        };
        assert_eq!(next("next"), id);
        // The old one can be damaged elsewhere.
        fs::remove_dir_all(old.join("seg_1")).unwrap();
        assert_eq!(next("of a damaged one"), id);
        fs::write(old.join("manifest.json"), "{").unwrap();
        assert_ne!(next("of an unreadable one"), id);
    }

    #[test]
    fn text_ids_without_a_key_are_refused() {
        type Way = fn(&Path) -> io::Result<()>;
        let ways: [Way; 4] = [
            |dir| TalonEngine::open(dir).map(drop),
            |dir| TalonEngine::open_read_only_live(dir).map(drop),
            |dir| TalonEngine::upgrade(dir).map(drop),
            |dir| StoredDocs::open(dir).map(drop),
        ];
        // Both a genuine format-2 text-ID index and a current one whose `id_key` was removed.
        let dir = Dir::new("without");
        let current = dir.0.join("current");
        let eng = TalonEngine::create_empty(&current, schema()).unwrap();
        eng.upsert(docs(&eng, &["x-1"])).unwrap();
        drop(eng);
        let mut manifest: serde_json::Value =
            serde_json::from_slice(&fs::read(current.join("manifest.json")).unwrap()).unwrap();
        // Without the chain hash too: a current manifest minus `id_key` alone would now (and
        // rightly) be refused for its hash, not for the missing key this test is about.
        let object = manifest.as_object_mut().unwrap();
        object.remove("id_key").unwrap();
        object.remove("prev_hash");
        object.remove("hash");
        fs::write(current.join("manifest.json"), manifest.to_string()).unwrap();

        let format2 = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/formats/2/index");
        for (label, index) in [("current", current.as_path()), ("format 2", format2.as_path())] {
            for (n, way) in ways.into_iter().enumerate() {
                let e = way(index).unwrap_err();
                assert_eq!(e.kind(), io::ErrorKind::InvalidData, "{label} way {n}: {e}");
                let e = e.to_string();
                assert!(
                    e.contains("`talonsearch import`") && e.contains("--rebuild"),
                    "{label} way {n}: {e}"
                );
            }
        }
    }

    #[test]
    fn writes_refuse_wrong_id_numbers_and_empty_text_keys() {
        let dir = Dir::new("wrong_number");
        let one = TalonEngine::create_empty(&dir.0.join("one"), schema()).unwrap();
        let other = TalonEngine::create_empty(&dir.0.join("other"), schema()).unwrap();
        let foreign = docs(&one, &["sku-1"]);
        assert_ne!(foreign[0].id, number(&other, "sku-1"));
        for err in [
            other.upsert(foreign.clone()).unwrap_err(),
            other.upsert_batch_live(foreign.clone()).unwrap_err(),
            {
                let token = other.sync_begin_held(crate::FilterSpec::default()).unwrap();
                let err = other.sync_put(&token, foreign.clone()).unwrap_err();
                other.sync_abort(&token).unwrap();
                err
            },
        ] {
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{err}");
            assert!(err.to_string().contains("does not match"), "{err}");
        }
        assert_eq!(other.get_doc(foreign[0].id).unwrap(), None);
        assert_eq!(other.sizes().documents, 0);

        let empty = [DocInput { id: 1, title: "mug".into(), ..DocInput::default() }];
        let built_dir = dir.0.join("built");
        let err =
            TalonEngine::build_from_docs_with_schema(&empty, &built_dir, schema(), 1).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{err}");
        assert!(err.to_string().contains("has no key"), "{err}");
        assert!(!built_dir.join("manifest.json").exists());
    }

    /// In every order in which one of the two can hide the other.
    #[test]
    fn a_build_refuses_two_ids_with_the_same_number() {
        let dir = Dir::new("same_number");
        let file = dir.0.join("docs.jsonl");
        let (one, other) = ("sku-1", "sku-2");
        for (at, ids) in [
            &[one, other][..],
            &[one, other, one],
            &[one, one, other, "a"],
            &[one, one, "a", one],
            &["a", one, other, other, one, one],
        ]
        .into_iter()
        .enumerate()
        {
            let line = |id: &&str| json!({ "id": id, "title": "mug" }).to_string() + "\n";
            fs::write(&file, ids.iter().map(line).collect::<String>()).unwrap();
            let index = dir.0.join(at.to_string());
            let mapper = DocMapper::with_key(&schema(), Some(IdKey::BY_LENGTH));
            let built = TalonEngine::build_with_mapper(&file, &index, schema(), &mapper, 2);
            let why = built.map(|(_, meta)| meta.doc_count).map_err(|e| e.to_string());
            if ids.contains(&other) {
                let why = why.unwrap_err();
                assert!(
                    why.contains("has the same hash as that of another document"),
                    "{ids:?}: {why}"
                );
            } else {
                assert_eq!(why, Ok(2));
            }
        }
    }

    #[test]
    fn an_error_about_an_id_names_no_document_that_was_there() {
        let dir = Dir::new("id_clash");
        let eng = TalonEngine::create_with_key(&dir.0, schema(), Some(IdKey::BY_LENGTH)).unwrap();
        let doc = |key: &str| DocInput {
            id: IdKey::BY_LENGTH.number_of(key),
            key: key.into(),
            ..DocInput::default()
        };
        let others: Vec<_> = (20..420).map(|len| doc(&"x".repeat(len))).collect();
        for in_segment in [false, true] {
            eng.upsert(vec![doc("their secret")]).unwrap();
            if in_segment {
                eng.compact(1).unwrap();
            }
            for more in [0, 400] {
                let docs = others.iter().take(more).cloned().chain([doc("my own clash")]).collect();
                let e = eng.upsert(docs).unwrap_err().to_string();
                assert!(e.contains("my own clash") && !e.contains("their secret"), "{e}");
            }
        }
        let e = eng.upsert(vec![doc("first"), doc("other")]).unwrap_err().to_string();
        assert!(e.contains("other") && !e.contains("first"), "{e}");
        let token = eng.sync_begin_held(crate::FilterSpec::default()).unwrap();
        eng.sync_put(&token, vec![doc("a-sync")]).unwrap();
        let e = eng.sync_put(&token, vec![doc("b-sync")]).unwrap_err().to_string();
        assert!(e.contains("b-sync") && !e.contains("a-sync"), "{e}");
    }

    /// The published values are for the key 00 01 .. 0f and the texts 00, 00 01, and so on.
    #[test]
    fn the_hash_is_siphash_1_3() {
        let bytes: Vec<u8> = (0..16).collect();
        let half = |at: usize| u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap());
        let numbers = [0, 1, 7, 8, 15].map(|n| siphash_1_3([half(0), half(8)], &bytes[..n]));
        assert_eq!(
            numbers,
            [
                0xabac_0158_050f_c4dc,
                14_552_427_766_023_178_899,
                15_245_385_783_003_124_032,
                3_931_806_377_309_739_662,
                15_213_397_504_630_561_110,
            ]
        );
    }

    #[test]
    fn a_key_is_written_and_read_and_never_shown() {
        let key = IdKey([0x0123, u64::MAX]);
        let json = serde_json::to_string(&key).unwrap();
        assert_eq!(json, r#""0000000000000123ffffffffffffffff""#);
        assert_eq!(serde_json::from_str::<IdKey>(&json).unwrap(), key);
        assert_eq!(format!("{key:?}"), "IdKey(..)");
        for wrong in [&json[..32], "\"+23", "7", "null"] {
            let wrong = wrong.trim_matches('"').to_owned();
            let wrong = serde_json::from_value::<IdKey>(wrong.into()).unwrap_err().to_string();
            assert!(wrong.contains("`id_key`") && !wrong.contains("123"), "{wrong}");
        }
        assert_ne!(IdKey::random(), IdKey::random());
    }
}
