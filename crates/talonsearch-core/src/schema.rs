use crate::analyzer::lowercase;
use crate::fields::FieldList;
use serde::{Deserialize, Serialize};

/// Per-index stemming configuration (18 Snowball languages + `none`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StemmerMode {
    #[default]
    English,
    None,
    Arabic,
    Danish,
    Dutch,
    Finnish,
    French,
    German,
    Greek,
    Hungarian,
    Italian,
    Norwegian,
    Portuguese,
    Romanian,
    Russian,
    Spanish,
    Swedish,
    Tamil,
    Turkish,
}

/// The settings of an index.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(try_from = "Settings")]
pub struct IndexSchema {
    /// What each field of the documents is.
    pub fields: FieldList,
    /// Whose word endings a search ignores.
    pub language: StemmerMode,
    /// Groups of words that a search takes for each other, such as `[["writeup", "warning"]]`.
    pub synonyms: Vec<Vec<String>>,
}

/// As they are written. What was a setting once is refused with what says the same now.
#[derive(Deserialize)]
struct Settings {
    #[serde(default)]
    fields: Option<FieldList>,
    #[serde(default)]
    language: StemmerMode,
    #[serde(default)]
    synonyms: Vec<Vec<String>>,
    #[serde(flatten)]
    others: serde_json::Map<String, serde_json::Value>,
}

impl TryFrom<Settings> for IndexSchema {
    type Error = String;

    fn try_from(given: Settings) -> Result<Self, String> {
        if let Some(other) = given.others.keys().next() {
            let now = match other.as_str() {
                "stemmer" => "it is called `language`",
                "stored" => "write it in `fields`, as in \"image\": \"keep\"; every field there is returned",
                "html" => "write it in `fields`, as in \"description\": \"html\"",
                "filters" => "write it in `fields`, as in \"brand\": \"filter\" or \"price\": \"number\"",
                "weight_title" | "weight_code" | "weight_body" => {
                    "write it in `fields`, as in \"name\": { \"is\": \"title\", \"weight\": 5 }"
                }
                "unknown_fields" => "a field that is not in `fields` is refused",
                "docstore_block_size" | "disk_order" => "it is no setting any more; leave it out",
                "id_type" => "write it in `fields`: \"id\": \"text_id\" for texts, \"id\": \"id\" for whole numbers",
                _ => "the settings are fields, language and synonyms",
            };
            return Err(format!("unknown setting `{other}`: {now}"));
        }
        Ok(Self {
            fields: given.fields.unwrap_or_default(),
            language: given.language,
            synonyms: given.synonyms,
        })
    }
}

/// Whether these are the settings in an index from before one list said what each field is. Each of those has a
/// `stemmer`.
pub(crate) fn is_from_before_the_list(settings: &[u8]) -> bool {
    serde_json::from_slice::<serde_json::Value>(settings).is_ok_and(|s| s.get("stemmer").is_some())
}

impl IndexSchema {
    /// `true` without settings for the documents: they have a number as ID, a title and a body.
    pub fn is_plain(&self) -> bool {
        self.fields == FieldList::default()
    }

    /// The first setting that differs in `other`, of those that a search or its answer depends on.
    pub fn differs_in(&self, other: &Self) -> Option<&'static str> {
        // Without `..`, so that a new setting is decided on here.
        let Self { fields, language, synonyms } = self;
        let same = [
            ("fields", *fields == other.fields),
            ("language", *language == other.language),
            ("synonyms", *synonyms == other.synonyms),
        ];
        same.into_iter().find_map(|(name, same)| (!same).then_some(name))
    }

    /// Expand a query token with configured single-word synonyms (lowercased).
    pub fn expand_synonyms(&self, token_lower: &str) -> Vec<String> {
        let mut out = vec![token_lower.to_owned()];
        for group in &self.synonyms {
            let group: Vec<String> = group.iter().map(|s| lowercase(s)).collect();
            if group.iter().any(|s| s == token_lower) {
                for low in group {
                    if !out.contains(&low) {
                        out.push(low);
                    }
                }
            }
        }
        out
    }
}
