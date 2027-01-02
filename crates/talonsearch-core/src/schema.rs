use crate::fields::FieldList;
use crate::synonyms::Synonyms;
use serde::{Deserialize, Serialize};

/// Per-index stemming configuration (28 Snowball languages + `none`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StemmerMode {
    #[default]
    English,
    None,
    Arabic,
    Catalan,
    Czech,
    Danish,
    Dutch,
    Estonian,
    Finnish,
    French,
    German,
    Greek,
    Hindi,
    Hungarian,
    Indonesian,
    Italian,
    Lithuanian,
    Norwegian,
    Persian,
    Polish,
    Portuguese,
    Romanian,
    Russian,
    Serbian,
    Spanish,
    Swedish,
    Tamil,
    Turkish,
    Ukrainian,
}

impl StemmerMode {
    /// Whether this build includes stemming support for `self`.
    pub const fn is_supported(self) -> bool {
        #[cfg(feature = "all-stemmers")]
        {
            let _ = self;
            true
        }
        #[cfg(not(feature = "all-stemmers"))]
        {
            matches!(self, Self::English | Self::None)
        }
    }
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
    pub synonyms: Synonyms,
    /// Whether documents that have a word just as it was typed come before those with another form of it.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub typed_words_first: bool,
    /// Whether every search, `searchIds`, and `complete` on this index must filter by its `customer` field.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub require_customer_filter: bool,
}

/// As they are written. What was a setting once is refused with what says the same now.
#[derive(Deserialize)]
struct Settings {
    #[serde(default)]
    fields: Option<FieldList>,
    #[serde(default)]
    language: StemmerMode,
    #[serde(default)]
    synonyms: Synonyms,
    #[serde(default)]
    typed_words_first: bool,
    #[serde(default)]
    require_customer_filter: bool,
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
                _ => "the settings are fields, language, synonyms, typed_words_first and require_customer_filter",
            };
            return Err(format!("unknown setting `{other}`: {now}"));
        }
        let schema = Self {
            fields: given.fields.unwrap_or_default(),
            language: given.language,
            synonyms: given.synonyms,
            typed_words_first: given.typed_words_first,
            require_customer_filter: given.require_customer_filter,
        };
        schema.validate()?;
        Ok(schema)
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

    /// Full-view schema with `private` fields indexed into `text`, for `include_private: true`.
    pub(crate) fn full_view(&self) -> Self {
        Self { fields: self.fields.with_private_searchable(), ..self.clone() }
    }

    /// Checks that the settings are valid together.
    pub fn validate(&self) -> Result<(), String> {
        if !self.language.is_supported() {
            return Err(format!(
                "language `{:?}` is not included in the English-only build; use the full build",
                self.language
            ));
        }
        self.synonyms.check()?;
        if self.require_customer_filter && self.fields.customer().is_none() {
            return Err(
                "`require_customer_filter` requires a `customer` field in `fields`".to_owned()
            );
        }
        Ok(())
    }

    /// Refuses a read filter that omits the `customer` field when `require_customer_filter` is on.
    pub fn check_customer_filter(&self, filter: &crate::doc::FilterSpec) -> std::io::Result<()> {
        if !self.require_customer_filter {
            return Ok(());
        }
        if filter.has_customer_filter() {
            return Ok(());
        }
        let customer = self.fields.customer().unwrap_or("customer");
        Err(crate::invalid_input(format!(
            "filter `{customer}` is required by this index's `require_customer_filter` setting"
        )))
    }

    /// The first setting that differs in `other`, of those that a search or its answer depends on.
    pub fn differs_in(&self, other: &Self) -> Option<&'static str> {
        // Without `..`, so that a new setting is decided on here.
        let Self { fields, language, synonyms, typed_words_first, require_customer_filter } = self;
        let same = [
            ("fields", *fields == other.fields),
            ("language", *language == other.language),
            ("synonyms", *synonyms == other.synonyms),
            ("require_customer_filter", *require_customer_filter == other.require_customer_filter),
            ("typed_words_first", *typed_words_first == other.typed_words_first),
        ];
        same.into_iter().find_map(|(name, same)| (!same).then_some(name))
    }
}
