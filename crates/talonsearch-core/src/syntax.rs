//! Says what in the text of a search has no effect, or another than its signs promise. The parser
//! searches for the words of such a text and goes on, as is right for text that people type.

use crate::doc::{QueryKind, SearchRequest};
use crate::mapping::{closest, DocMapper};

const FIELDS: [&str; 3] = ["title", "code", "body"];
const OR_EXCLUDED: &str =
    "OR does not join an excluded word, which is left out of all results; put it at the end";

/// Checks `text`, which was read as `req`. The error names the piece and what to write instead.
pub(crate) fn check(text: &str, req: &SearchRequest, mapper: &DocMapper) -> Result<(), String> {
    let wrong = |piece: &str, why: &str| {
        let at = text[..piece.as_ptr().addr() - text.as_ptr().addr()].chars().count() + 1;
        let shown: String = piece.chars().take(40).collect();
        Err(format!("invalid search: `{shown}` at character {at}: {why}"))
    };
    let named = mapper.text_fields();
    let all = text.trim();
    let mut rest = all;
    if let Some(after) = all.strip_prefix('@') {
        let names = if let Some(inner) = after.strip_prefix('(') {
            let Some(close) = inner.find(')') else {
                return wrong(all, "the list of fields has no `)`");
            };
            rest = &inner[close + 1..];
            &inner[..close]
        } else {
            let end = after.find(char::is_whitespace).unwrap_or(after.len());
            rest = &after[end..];
            &after[..end]
        };
        let grouped = after.starts_with('(');
        if !grouped && names.contains(',') {
            return wrong(
                names,
                "several fields are written in parentheses, as in `@(title,code)`",
            );
        }
        let built_in = |n: &str| {
            FIELDS.iter().any(|f| f.eq_ignore_ascii_case(n))
                || (!grouped && n.eq_ignore_ascii_case("title_and_code"))
        };
        let list = || names.split([',', ' ']).filter(|n| !n.is_empty());
        let unknown = list().find(|n| !built_in(n) && !named.contains(n));
        // Next to one of the caller's names, `Title` is not read as `title`.
        let other_case = || list().find(|n| !named.contains(n)).filter(|_| !list().all(built_in));
        if let Some(bad) = unknown.or_else(other_case) {
            let hint = closest(bad, named.iter().copied()).map_or_else(
                || format!("the fields to search in are {}", named.join(", ")),
                |near| format!("did you mean `@{near}`?"),
            );
            return wrong(bad, &format!("no field to search in has this name; {hint}"));
        }
        if list().next().is_none() {
            return wrong(all, "`@` needs the name of a field, as in `@title mug`");
        }
        // The scope as the parser gets it, with its own names.
        let read = mapper.rewrite_query(all).to_ascii_lowercase();
        let scope = read.strip_prefix("@(").and_then(|r| r.split_once(')')).map_or(names, |r| r.0);
        let [title, code, body] =
            FIELDS.map(|f| scope.split([',', ' ']).any(|n| n.eq_ignore_ascii_case(f)));
        if body && title != code {
            return wrong(names, "a search is in one field, in title and code together, or in all");
        }
        if rest.trim().is_empty() {
            return wrong(all, "there is nothing to search for in the field; add a word, or `*`");
        }
    }
    rest = rest.trim();

    // A phrase is followed by excluded words only, so what is left is read as other words are.
    let is_phrase = matches!(req.query, QueryKind::Phrase { .. });
    if let Some(quote) = rest.find('"') {
        if rest.matches('"').count() % 2 == 1 {
            let last = rest.rfind('"').unwrap_or(quote);
            return wrong(&rest[last..], "the quote has no partner; a phrase is `\"red mug\"`");
        }
        if !is_phrase {
            return wrong(
                &rest[quote..],
                "a phrase stands alone, or before excluded words, as in `\"red mug\" -blue`",
            );
        }
        rest = rest[1..].split_once('"').map_or("", |(_, tail)| tail).trim_start();
        if let Some(slop) = rest.strip_prefix('~') {
            let end = slop.find(|c: char| !c.is_ascii_digit()).unwrap_or(slop.len());
            if slop[..end].parse::<u32>().map_or(true, |n| n > 32) {
                return wrong(rest, "a phrase can have up to 32 words between its own");
            }
            rest = &slop[end..];
        }
    }

    let is_typo = matches!(req.query, QueryKind::Fuzzy { .. });
    let is_part = matches!(
        req.query,
        QueryKind::Prefix { .. } | QueryKind::Infix { .. } | QueryKind::InfixTerms { .. }
    );
    let (mut last, mut joined): (Option<&str>, Option<&str>) = (None, None);
    let (mut after_word, mut after_excluded) = (is_phrase, false);
    for token in pieces(rest) {
        if matches!(token, "AND" | "OR" | "|") {
            if !after_word || is_phrase {
                return wrong(token, "it needs a word on both sides; in lower case it is a word");
            }
            let or = token != "AND";
            if or && after_excluded {
                return wrong(token, OR_EXCLUDED);
            }
            if joined.is_some_and(|before| (before != "AND") != or) {
                return wrong(
                    token,
                    "AND and OR in one search join all words with OR; use one of them",
                );
            }
            (last, joined, after_word) = (Some(token), Some(token), false);
            continue;
        }
        if token == "NOT" {
            if last == Some("NOT") {
                return wrong(token, "there are two in a row");
            }
            if matches!(last, Some("OR" | "|")) {
                return wrong(token, OR_EXCLUDED);
            }
            (last, after_word) = (Some(token), false);
            continue;
        }
        let excluded = last == Some("NOT") || token.starts_with('-');
        if excluded && matches!(last, Some("OR" | "|")) {
            return wrong(token, OR_EXCLUDED);
        }
        (last, after_word, after_excluded) = (None, true, excluded);
        if token == "-" {
            return wrong(token, "to exclude a word, write `-` right before it, as in `-blue`");
        }
        if excluded && token.contains(['*', '~']) {
            return wrong(token, "only whole words can be excluded, without `*` or `~`");
        }
        if excluded && !token.contains(char::is_alphanumeric) {
            return wrong(token, "it has no word to exclude");
        }
        // The parser skips signs before a word.
        let bare = token.trim_start_matches(|c: char| !c.is_alphanumeric() && c != '@');
        if bare.starts_with('@') {
            return wrong(
                token,
                "a field is named once, at the start, and holds for the whole search",
            );
        }
        if let Some((name, _)) = bare.split_once(':') {
            if let Some(f) = named.iter().find(|f| f.eq_ignore_ascii_case(name)) {
                return wrong(token, &format!("to search in one field, start with `@{f}`"));
            }
        }
        if token.contains('~') {
            let form = token.strip_prefix('~').map_or_else(
                || token.split_once('~').is_some_and(|(_, n)| matches!(n, "1" | "2")),
                |word| !word.is_empty() && !word.contains('~'),
            );
            if !is_typo || rest != token {
                return wrong(token, "a word with `~` stands alone in a search");
            }
            if !form {
                return wrong(token, "write `word~1` or `word~2`, for one or two typos");
            }
        }
        if token.contains('*') && !is_part && token != "*" {
            let inner = token.strip_prefix('*').and_then(|t| t.strip_suffix('*'));
            return wrong(
                token,
                if inner.is_some_and(|i| i.chars().count() == 1) {
                    "a part of a word needs two letters or more"
                } else {
                    "`mug*` stands alone in a search, and with `*mug*` every word is written so"
                },
            );
        }
        let word = token.trim_matches(['*', '~']);
        let word = if is_typo { word.split('~').next().unwrap_or(word) } else { word };
        if !excluded && (is_typo || is_part) && !word.chars().all(crate::fold::in_word) {
            return wrong(token, "with `*` or `~`, a word has letters and digits only");
        }
        if token == "*" && !matches!(req.query, QueryKind::MatchAll) {
            return wrong(token, "`*` finds everything only alone or before excluded words");
        }
    }
    if let Some(token) = last {
        return wrong(token, "it needs a word after it; in lower case it is a word");
    }
    if joined.is_some() {
        if let Some(p) = rest
            .split_whitespace()
            .find(|t| t.starts_with('(') || (t.ends_with(')') && !t.contains('(')))
        {
            return wrong(p, "parentheses do not group words");
        }
    }
    let nothing = match &req.query {
        QueryKind::Terms { terms, .. } | QueryKind::Phrase { terms, .. } => terms.is_empty(),
        _ => false,
    };
    if nothing && !all.is_empty() {
        return wrong(all, "it has no word to search for");
    }
    Ok(())
}

/// The words and signs of `text`: split at spaces, and before and after `|`.
fn pieces(text: &str) -> impl Iterator<Item = &str> {
    text.split_whitespace()
        .flat_map(|t| {
            t.split_inclusive('|').flat_map(|p| match p.strip_suffix('|') {
                Some(word) => [word, &p[word.len()..]],
                None => [p, ""],
            })
        })
        .filter(|p| !p.is_empty())
}

#[cfg(test)]
mod tests {
    use crate::{DocMapper, IndexSchema, ParsedSearchRequest, QueryKind};

    fn check(query: &str, mapper: &DocMapper) -> Result<(), String> {
        let ask = |strict_syntax| {
            let query = query.to_owned();
            ParsedSearchRequest { query, strict_syntax, ..ParsedSearchRequest::default() }
                .into_search_request(mapper)
        };
        assert!(ask(false).is_ok(), "{query}: refused without the option");
        ask(true).map(|_| ())
    }

    #[test]
    fn what_the_guide_shows_passes() {
        let mapper = DocMapper::new(&IndexSchema::default());
        for query in [
            "",
            "*",
            "* -blue",
            "mug",
            "enamel mug",
            "family | leave",
            "family|leave",
            "family OR leave",
            "overtime AND california",
            "a AND NOT b",
            "-a AND b",
            "a OR b -c",
            "@(title,code,body) mug",
            "@title body (x)",
            "family -overtime",
            "-overtime",
            "policy NOT draft",
            "this and that or not",
            "@title mug",
            "@Title mug",
            "@title *",
            "@title_and_code mug",
            "@(title,code) mug",
            "@(title, code) *ueen*",
            "\"paid family leave\"",
            "\"family leave\"~3",
            "\"family leave\"~32 -draft NOT old",
            "@body \"red mug\" -blue",
            "pol*",
            "@title pol*",
            "*ueen*",
            "*overtime*|*wage*",
            "*ab* OR *cd*",
            "*ab* *cd* -blue",
            "*ab* AND *cd*",
            "atendance~1",
            "atendance~2",
            "~atendance",
            "e-mail (draft) 50% me@example.com",
            "note:mug -e-mail",
        ] {
            assert_eq!(check(query, &mapper), Ok(()), "{query}");
        }
    }

    #[test]
    fn a_sign_without_its_effect_is_refused_with_its_place() {
        let mapper = DocMapper::new(&IndexSchema::default());
        for (query, piece, at, why) in [
            ("@titel backpack", "titel", 2, "did you mean `@title`?"),
            ("@price mug", "price", 2, "are code, title, body"),
            ("@(title,cod) mug", "cod", 9, "did you mean `@code`?"),
            ("@(title mug", "@(title mug", 1, "no `)`"),
            ("@() mug", "@() mug", 1, "needs the name"),
            ("@title,code mug", "title,code", 2, "in parentheses"),
            ("@title, mug", "title,", 2, "in parentheses"),
            ("@(title, body) mug", "title, body", 3, "together, or in all"),
            ("@(Code,body) mug", "Code,body", 3, "together, or in all"),
            ("@title", "@title", 1, "nothing to search for"),
            ("mug @title red", "@title", 5, "at the start"),
            ("red title:mug", "title:mug", 5, "start with `@title`"),
            ("CODE:123", "CODE:123", 1, "start with `@code`"),
            ("mug -title:draft", "-title:draft", 5, "start with `@title`"),
            ("(title:draft) mug", "(title:draft)", 1, "start with `@title`"),
            ("mug -@title", "-@title", 5, "at the start"),
            ("(@title) mug", "(@title)", 1, "at the start"),
            ("\"backpack", "\"backpack", 1, "no partner"),
            ("für 5\" mug", "\" mug", 6, "no partner"),
            ("blue \"red mug\"", "\"red mug\"", 6, "stands alone"),
            ("\"red mug\" AND blue", "\"red mug\" AND blue", 1, "stands alone"),
            ("\"red mug\"~40", "~40", 10, "up to 32"),
            ("\"red mug\" NOT", "NOT", 11, "a word after it"),
            ("backpack AND", "AND", 10, "a word after it"),
            ("OR backpack", "OR", 1, "both sides"),
            ("a AND OR b", "OR", 7, "both sides"),
            ("a|", "|", 2, "a word after it"),
            ("a || b", "|", 4, "both sides"),
            ("a NOT NOT b", "NOT", 7, "two in a row"),
            ("a AND b OR c", "OR", 9, "use one of them"),
            ("a AND b|c", "|", 8, "use one of them"),
            ("(a OR b) c", "(a", 1, "parentheses"),
            ("mug - blue", "-", 5, "right before it"),
            ("\"red mug\" -!", "-!", 11, "no word to exclude"),
            ("mug -blu*", "-blu*", 5, "only whole words"),
            ("mug NOT blu~1", "blu~1", 9, "only whole words"),
            ("backpack~3", "backpack~3", 1, "`word~1` or `word~2`"),
            ("backpack~", "backpack~", 1, "`word~1` or `word~2`"),
            ("red backpak~1", "backpak~1", 5, "stands alone"),
            ("red|backpak~1", "backpak~1", 5, "stands alone"),
            ("backpak~1|red", "backpak~1", 1, "stands alone"),
            ("red\tbackpak~1", "backpak~1", 5, "stands alone"),
            ("a|-b", "-b", 3, "put it at the end"),
            ("-a|b", "|", 3, "put it at the end"),
            ("mug NOT a|b", "|", 10, "put it at the end"),
            ("a|NOT b", "NOT", 3, "put it at the end"),
            ("*cd* -blue|*ab*", "|", 11, "put it at the end"),
            ("a OR NOT b", "NOT", 6, "put it at the end"),
            ("a | -b", "-b", 5, "put it at the end"),
            ("-a OR b", "OR", 4, "put it at the end"),
            ("a NOT b OR c", "OR", 9, "put it at the end"),
            ("e-mail~1", "e-mail~1", 1, "letters and digits only"),
            ("*e-ma*", "*e-ma*", 1, "letters and digits only"),
            ("*a*", "*a*", 1, "two letters or more"),
            ("*ab* *c*", "*ab*", 1, "every word is written so"),
            ("red mu*", "mu*", 5, "stands alone"),
            ("*mug", "*mug", 1, "`*mug*`"),
            ("mug *", "*", 5, "before excluded words"),
            ("?!", "?!", 1, "no word"),
        ] {
            let error = check(query, &mapper).expect_err(query);
            let start = format!("invalid search: `{piece}` at character {at}: ");
            assert!(error.starts_with(&start) && error.contains(why), "{query}: {error}");
        }
    }

    #[test]
    fn fields_have_the_names_of_the_caller() {
        let schema = r#"{"fields":{"title":"name","code":["sku","maker"]}}"#;
        let mapper = DocMapper::new(&serde_json::from_str(schema).unwrap());
        for query in ["@name mug", "@sku mug", "@(name,maker) mug", "@title mug", "@body mug"] {
            assert_eq!(check(query, &mapper), Ok(()), "{query}");
        }
        for (query, near) in
            [("@nme mug", "@name"), ("@(name,makr) mug", "@maker"), ("@(name,Title) mug", "@title")]
        {
            let error = check(query, &mapper).expect_err(query);
            assert!(error.ends_with(&format!("did you mean `{near}`?")), "{error}");
        }
        assert!(check("Name:mug", &mapper).unwrap_err().ends_with("start with `@name`"));
        assert!(check("@(name,body) mug", &mapper).is_err());
        assert!(check("@(sku,body) mug", &mapper).is_err());
    }

    /// Every search of up to five of these pieces that passes means what it says.
    #[test]
    fn what_passes_is_read_as_written() {
        const PIECES: [&str; 10] =
            ["a", "b|c", "-d", "e|-f", "NOT", "AND", "OR", "|", "g~1", "*hi*"];
        let mapper = DocMapper::new(&IndexSchema::default());
        let mut passed = 0;
        for n in 0..PIECES.len().pow(5) {
            let mut left = n;
            let picked = std::iter::repeat_with(|| (PIECES[left % 10], left /= 10).0);
            let query = picked.take(5).collect::<Vec<_>>().join(" ");
            // Shorter ones too: `a` first is as good as nothing before `AND`, so cut there.
            let query = query.strip_prefix("a a ").unwrap_or(&query);
            let ask = |strict_syntax| {
                let query = query.to_owned();
                ParsedSearchRequest { query, strict_syntax, ..ParsedSearchRequest::default() }
                    .into_search_request(&mapper)
            };
            let Ok(req) = ask(true) else { continue };
            passed += 1;
            let spaced = query.replace('|', " | ");
            let (mut found, mut excluded, mut not) = (Vec::new(), Vec::new(), false);
            for piece in spaced.split_whitespace() {
                match piece {
                    "NOT" => not = true,
                    "AND" | "OR" | "|" => assert!(!not, "{query}"),
                    _ if not || piece.starts_with('-') => {
                        excluded.push(piece.trim_start_matches('-'));
                        not = false;
                    }
                    _ => found.push(piece.trim_matches('*')),
                }
            }
            let all = spaced.contains(" AND ");
            assert_eq!(req.exclude_terms, excluded, "{query}");
            match req.query {
                QueryKind::Terms { terms, require_all, .. } => {
                    assert_eq!(
                        (terms, require_all),
                        (found.iter().map(ToString::to_string).collect(), all),
                        "{query}"
                    );
                }
                QueryKind::InfixTerms { .. } | QueryKind::Infix { .. } => {
                    assert!(found.iter().all(|w| *w == "hi"), "{query}");
                }
                QueryKind::MatchAll => assert!(found.is_empty(), "{query}"),
                other => panic!("{query}: {other:?}"),
            }
        }
        assert!(passed > 1000, "{passed}");
    }
}
