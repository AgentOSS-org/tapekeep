use std::collections::BTreeSet;

use crate::StoreError;

pub(crate) const VIEWS: [&str; 7] = [
    "v_traces",
    "v_spans",
    "v_scores",
    "v_signals",
    "v_signal_hits",
    "v_datasets",
    "v_eval_runs",
];

const MAX_SQL_BYTES: usize = 20_000;
const MAX_DEPTH: usize = 50;

const BANNED_WORDS: &[&str] = &[
    "alter",
    "analyze",
    "attach",
    "begin",
    "call",
    "checkpoint",
    "cluster",
    "commit",
    "copy",
    "create",
    "current_catalog",
    "current_role",
    "current_schema",
    "current_user",
    "deallocate",
    "declare",
    "delete",
    "detach",
    "discard",
    "do",
    "drop",
    "execute",
    "explain",
    "grant",
    "import",
    "indexed",
    "insert",
    "into",
    "listen",
    "load",
    "load_extension",
    "lock",
    "merge",
    "move",
    "notify",
    "pragma",
    "prepare",
    "reassign",
    "refresh",
    "reindex",
    "release",
    "replace",
    "reset",
    "returning",
    "revoke",
    "rollback",
    "savepoint",
    "session_user",
    "set",
    "share",
    "show",
    "system_user",
    "table",
    "truncate",
    "unlisten",
    "update",
    "user",
    "vacuum",
];

const BANNED_PREFIXES: &[&str] = &["pg_", "sqlite_", "lo_", "information_schema", "tk_sql_"];

// why: these casts look things up in the catalog of PostgreSQL
const BANNED_TYPES: &[&str] = &[
    "regclass",
    "regcollation",
    "regconfig",
    "regdictionary",
    "regnamespace",
    "regoper",
    "regoperator",
    "regproc",
    "regprocedure",
    "regrole",
    "regtype",
];

// why: a table expression with one of these names could reach the real table once its scope has ended
pub(crate) const REAL_TABLES: &[&str] = &[
    "audit_log",
    "collector_heartbeats",
    "dataset_items",
    "datasets",
    "eval_results",
    "eval_runs",
    "events",
    "events_fts",
    "events_fts_config",
    "events_fts_data",
    "events_fts_docsize",
    "events_fts_idx",
    "files_touched",
    "ingest_batches",
    "operator_sessions",
    "operator_teams",
    "operators",
    "scores",
    "sessions",
    "signal_hits",
    "signal_proposals",
    "signal_rules",
    "tapekeep_schema_migrations",
    "teams",
    "tokens",
    "tool_calls",
    "usage_tokens",
];

pub(crate) const FUNCTIONS: &[&str] = &[
    "abs",
    "age",
    "array_agg",
    "ascii",
    "avg",
    "bool_and",
    "bool_or",
    "btrim",
    "cast",
    "ceil",
    "ceiling",
    "char",
    "char_length",
    "chr",
    "coalesce",
    "concat",
    "concat_ws",
    "corr",
    "count",
    "cube",
    "cume_dist",
    "date",
    "date_part",
    "date_trunc",
    "datetime",
    "dense_rank",
    "every",
    "exp",
    "extract",
    "first_value",
    "floor",
    "greatest",
    "group_concat",
    "grouping",
    "hex",
    "ifnull",
    "iif",
    "initcap",
    "instr",
    "json",
    "json_agg",
    "json_array",
    "json_array_length",
    "json_build_object",
    "json_extract",
    "json_extract_path",
    "json_extract_path_text",
    "json_group_array",
    "json_group_object",
    "json_object",
    "json_object_agg",
    "json_type",
    "json_typeof",
    "json_valid",
    "jsonb_agg",
    "jsonb_array_length",
    "jsonb_build_object",
    "jsonb_extract_path",
    "jsonb_extract_path_text",
    "jsonb_object_agg",
    "jsonb_typeof",
    "julianday",
    "lag",
    "last_value",
    "lead",
    "least",
    "left",
    "length",
    "ln",
    "log",
    "log10",
    "log2",
    "lower",
    "ltrim",
    "make_date",
    "make_interval",
    "max",
    "median",
    "min",
    "mod",
    "mode",
    "now",
    "nth_value",
    "ntile",
    "nullif",
    "octet_length",
    "percent_rank",
    "percentile",
    "percentile_cont",
    "percentile_disc",
    "position",
    "pow",
    "power",
    "printf",
    "rank",
    "regexp_count",
    "regexp_match",
    "regexp_replace",
    "reverse",
    "right",
    "rollup",
    "round",
    "row_number",
    "rtrim",
    "sets",
    "sign",
    "split_part",
    "sqrt",
    "starts_with",
    "stddev",
    "stddev_pop",
    "stddev_samp",
    "strftime",
    "string_agg",
    "strpos",
    "substr",
    "substring",
    "sum",
    "time",
    "timediff",
    "to_char",
    "to_date",
    "to_json",
    "to_jsonb",
    "to_timestamp",
    "total",
    "trim",
    "trunc",
    "typeof",
    "unicode",
    "unixepoch",
    "upper",
    "var_pop",
    "var_samp",
    "variance",
    "width_bucket",
];

pub(crate) const TABLE_FUNCTIONS: &[&str] = &[
    "generate_series",
    "json_array_elements",
    "json_array_elements_text",
    "json_each",
    "json_each_text",
    "json_object_keys",
    "json_tree",
    "jsonb_array_elements",
    "jsonb_array_elements_text",
    "jsonb_each",
    "jsonb_each_text",
    "jsonb_object_keys",
    "unnest",
];

const TYPES: &[&str] = &[
    "bigint",
    "bool",
    "boolean",
    "char",
    "character",
    "date",
    "dec",
    "decimal",
    "double",
    "float",
    "float4",
    "float8",
    "int",
    "int2",
    "int4",
    "int8",
    "integer",
    "interval",
    "json",
    "jsonb",
    "numeric",
    "real",
    "smallint",
    "text",
    "time",
    "timestamp",
    "timestamptz",
    "timetz",
    "varchar",
];

const WORDS_BEFORE_A_PARENTHESIS: &[&str] = &[
    "all",
    "and",
    "any",
    "as",
    "between",
    "by",
    "case",
    "distinct",
    "else",
    "escape",
    "except",
    "exists",
    "filter",
    "for",
    "from",
    "group",
    "having",
    "ilike",
    "in",
    "intersect",
    "is",
    "join",
    "lateral",
    "like",
    "limit",
    "materialized",
    "not",
    "offset",
    "on",
    "or",
    "over",
    "select",
    "similar",
    "some",
    "then",
    "to",
    "union",
    "using",
    "values",
    "when",
    "where",
];

const WORDS_BEFORE_A_STRING: &[&str] = &[
    "all", "and", "as", "between", "by", "case", "distinct", "else", "escape", "for", "from",
    "glob", "having", "ilike", "in", "is", "like", "match", "not", "on", "or", "regexp", "select",
    "similar", "then", "to", "when", "where", "zone",
];

const CALLS_WITH_FROM: &[&str] = &["extract", "position", "substring", "trim"];

#[derive(Debug, Clone, PartialEq)]
enum Token {
    Word(String),
    Quoted(String),
    Text(String),
    Number(String),
    Sign(char),
}

use Token::{Number, Quoted, Sign, Text, Word};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CheckedQuery {
    sql: String,
    names: BTreeSet<String>,
}

impl CheckedQuery {
    pub fn sql(&self) -> &str {
        &self.sql
    }

    // why: the names that the query itself gives with WITH, in lower case. `check` lets none of them be a real table
    pub fn names(&self) -> &BTreeSet<String> {
        &self.names
    }

    #[cfg(test)]
    pub fn unchecked(sql: &str) -> Self {
        Self {
            sql: sql.into(),
            names: BTreeSet::new(),
        }
    }
}

fn refuse<T>(why: impl std::fmt::Display) -> Result<T, StoreError> {
    Err(StoreError::InvalidInput(format!(
        "this SQL is not allowed: {why}"
    )))
}

// why: the first of two guards. Both databases also run the query where only the views can be read
pub(crate) fn check(sql: &str) -> Result<CheckedQuery, StoreError> {
    if sql.len() > MAX_SQL_BYTES {
        return refuse(format!("it has more than {MAX_SQL_BYTES} bytes"));
    }
    let (mut tokens, clean) = read_tokens(sql)?;
    let mut clean = clean.trim_end().to_string();
    if tokens.last() == Some(&Sign(';')) {
        tokens.pop();
        clean.pop();
    }
    if tokens.contains(&Sign(';')) {
        return refuse("send one statement at a time");
    }
    match tokens.first() {
        None => return refuse("it is empty"),
        Some(Word(w)) if w == "select" || w == "with" => {}
        Some(_) => return refuse("it must start with SELECT or WITH"),
    }
    check_words(&tokens)?;
    let named = table_expressions(&tokens)?;
    check_calls(&tokens, &named.at)?;
    check_tables(&tokens, &named)?;
    Ok(CheckedQuery {
        sql: clean,
        names: named.names.iter().map(|n| n.to_lowercase()).collect(),
    })
}

fn is_word_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

// why: comments are left out of the text that runs, since the two databases do not agree on where one ends
fn read_tokens(sql: &str) -> Result<(Vec<Token>, String), StoreError> {
    let chars: Vec<char> = sql.chars().collect();
    let (mut tokens, mut clean) = (Vec::new(), String::with_capacity(sql.len()));
    let mut at = 0;
    while let Some(&c) = chars.get(at) {
        let next = chars.get(at + 1).copied();
        let start = at;
        match c {
            ' ' | '\t' | '\n' | '\r' => at += 1,
            '-' if next == Some('-') => {
                while chars.get(at).is_some_and(|c| *c != '\n') {
                    at += 1;
                }
                clean.push(' ');
                continue;
            }
            '/' if next == Some('*') => {
                let rest: String = chars[at + 2..].iter().collect();
                let Some(end) = rest.find("*/") else {
                    return refuse("a comment does not end");
                };
                if rest[..end].contains("/*") {
                    return refuse("a comment holds another comment");
                }
                at += 2 + rest[..end].chars().count() + 2;
                clean.push(' ');
                continue;
            }
            '\'' | '"' => {
                let mut held = String::new();
                loop {
                    at += 1;
                    match chars.get(at) {
                        None => return refuse("a quote does not end"),
                        Some('\0') => return refuse("it holds a null character"),
                        Some(q) if *q == c => {
                            if chars.get(at + 1) != Some(&c) {
                                break;
                            }
                            at += 1;
                            held.push(c);
                        }
                        Some(other) => held.push(*other),
                    }
                }
                at += 1;
                if chars.get(at).is_some_and(|c| is_word_char(*c)) {
                    return refuse("a quote ends right before a word");
                }
                tokens.push(if c == '"' { Quoted(held) } else { Text(held) });
            }
            '0'..='9' => {
                at = end_of_number(&chars, at);
                if chars
                    .get(at)
                    .is_some_and(|c| is_word_char(*c) || *c == '\'' || *c == '"')
                {
                    return refuse("a number ends right before a word");
                }
                tokens.push(Number(chars[start..at].iter().collect()));
            }
            '.' if next.is_some_and(|c| c.is_ascii_digit())
                && !matches!(tokens.last(), Some(Word(_) | Quoted(_) | Sign(')'))) =>
            {
                at = end_of_number(&chars, at);
                if chars.get(at).is_some_and(|c| is_word_char(*c)) {
                    return refuse("a number ends right before a word");
                }
                tokens.push(Number(chars[start..at].iter().collect()));
            }
            c if is_word_char(c) => {
                while chars.get(at).is_some_and(|c| is_word_char(*c)) {
                    at += 1;
                }
                if matches!(chars.get(at), Some('\'' | '"')) {
                    return refuse("a word ends right before a quote");
                }
                let word: String = chars[start..at].iter().collect();
                tokens.push(Word(word.to_ascii_lowercase()));
            }
            '&' if matches!(next, Some('\'' | '"')) => {
                return refuse("put a space between & and a quote");
            }
            '(' | ')' | ',' | '.' | ';' | '+' | '-' | '*' | '/' | '%' | '=' | '<' | '>' | '!'
            | '|' | '&' | '~' | '^' | '#' => {
                at += 1;
                tokens.push(Sign(c));
            }
            ':' if next == Some(':') => {
                at += 2;
                tokens.push(Sign(':'));
            }
            c if c.is_control() => return refuse("it holds a control character"),
            c => return refuse(format!("the character {c} has no place here")),
        }
        clean.extend(&chars[start..at]);
    }
    Ok((tokens, clean))
}

fn end_of_number(chars: &[char], mut at: usize) -> usize {
    let is_digit = |at: usize| chars.get(at).is_some_and(char::is_ascii_digit);
    while is_digit(at) {
        at += 1;
    }
    if chars.get(at) == Some(&'.') {
        at += 1;
        while is_digit(at) {
            at += 1;
        }
    }
    if matches!(chars.get(at), Some('e' | 'E')) {
        let sign = usize::from(matches!(chars.get(at + 1), Some('+' | '-')));
        if is_digit(at + 1 + sign) {
            at += 1 + sign;
            while is_digit(at) {
                at += 1;
            }
        }
    }
    at
}

fn is_sign(tokens: &[Token], at: usize, sign: char) -> bool {
    tokens.get(at) == Some(&Sign(sign))
}

fn is_word(tokens: &[Token], at: usize, word: &str) -> bool {
    matches!(tokens.get(at), Some(Word(w)) if w == word)
}

fn before(at: usize, back: usize) -> usize {
    at.checked_sub(back).unwrap_or(usize::MAX)
}

fn check_words(tokens: &[Token]) -> Result<(), StoreError> {
    let mut depth = 0usize;
    for (at, token) in tokens.iter().enumerate() {
        match token {
            Word(w) if BANNED_WORDS.contains(&w.as_str()) => {
                return refuse(format!("the word {} is refused", w.to_uppercase()));
            }
            Word(name) | Quoted(name) => {
                let name = name.to_lowercase();
                if BANNED_PREFIXES.iter().any(|p| name.starts_with(p))
                    || BANNED_TYPES.contains(&name.as_str())
                    || name == "load_extension"
                {
                    return refuse(format!("the name {name} is refused"));
                }
                let is_type = TYPES.contains(&name.as_str());
                if matches!(tokens.get(at + 1), Some(Text(_)))
                    && !is_type
                    && !(matches!(token, Word(_)) && WORDS_BEFORE_A_STRING.contains(&name.as_str()))
                {
                    return refuse(format!("a text right after {name} is refused"));
                }
                if is_sign(tokens, before(at, 1), ':') && !is_type {
                    return refuse(format!("a cast to {name} is refused"));
                }
            }
            Text(_) if is_sign(tokens, at + 1, '(') => {
                return refuse("a text cannot name a function");
            }
            Sign('(') => {
                depth += 1;
                if depth > MAX_DEPTH {
                    return refuse(format!("it nests more than {MAX_DEPTH} parentheses"));
                }
            }
            Sign(')') => match depth.checked_sub(1) {
                Some(outer) => depth = outer,
                None => return refuse("a parenthesis is closed that was never opened"),
            },
            Sign('.') if is_sign(tokens, before(at, 1), ')') => {
                return refuse("a dot after a parenthesis is refused");
            }
            Sign(':') if !matches!(tokens.get(at + 1), Some(Word(_))) => {
                return refuse("a cast needs a type");
            }
            _ => {}
        }
    }
    if depth > 0 {
        return refuse("a parenthesis is not closed");
    }
    Ok(())
}

#[derive(Default)]
struct Named {
    names: BTreeSet<String>,
    at: BTreeSet<usize>,
}

fn after_parentheses(tokens: &[Token], open: usize) -> usize {
    let mut depth = 0usize;
    for (at, token) in tokens.iter().enumerate().skip(open) {
        match token {
            Sign('(') => depth += 1,
            Sign(')') => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return at + 1;
                }
            }
            _ => {}
        }
    }
    tokens.len()
}

fn table_expressions(tokens: &[Token]) -> Result<Named, StoreError> {
    let mut named = Named::default();
    for start in 0..tokens.len() {
        let begins = start == 0 || is_sign(tokens, before(start, 1), '(');
        if !(begins && is_word(tokens, start, "with")) {
            continue;
        }
        let mut at = start + 1;
        if is_word(tokens, at, "recursive") {
            at += 1;
        }
        loop {
            let Some(Word(name) | Quoted(name)) = tokens.get(at) else {
                return refuse("WITH needs a name");
            };
            let lower = name.to_lowercase();
            if VIEWS.contains(&lower.as_str()) || REAL_TABLES.contains(&lower.as_str()) {
                return refuse(format!("WITH cannot give the name {lower} a new meaning"));
            }
            named.names.insert(name.clone());
            named.at.insert(at);
            at += 1;
            if is_sign(tokens, at, '(') {
                at = after_parentheses(tokens, at);
            }
            if !is_word(tokens, at, "as") {
                return refuse(format!("WITH {lower} needs an AS"));
            }
            at += 1;
            if is_word(tokens, at, "not") {
                at += 1;
            }
            if is_word(tokens, at, "materialized") {
                at += 1;
            }
            if !is_sign(tokens, at, '(') {
                return refuse(format!("WITH {lower} AS needs a query in parentheses"));
            }
            at = after_parentheses(tokens, at);
            if !is_sign(tokens, at, ',') {
                break;
            }
            at += 1;
        }
    }
    Ok(named)
}

fn check_calls(tokens: &[Token], named_at: &BTreeSet<usize>) -> Result<(), StoreError> {
    let mut casts: Vec<bool> = Vec::new();
    for (at, token) in tokens.iter().enumerate() {
        match token {
            Sign('(') => casts.push(is_word(tokens, before(at, 1), "cast")),
            Sign(')') => {
                casts.pop();
            }
            Word(w) if w == "as" && casts.last() == Some(&true) => match tokens.get(at + 1) {
                Some(Word(kind)) if TYPES.contains(&kind.as_str()) => {}
                _ => return refuse("a cast to this type is refused"),
            },
            _ => {}
        }
        let (Word(name) | Quoted(name)) = token else {
            continue;
        };
        if !is_sign(tokens, at + 1, '(') || named_at.contains(&at) {
            continue;
        }
        if is_sign(tokens, before(at, 1), '.') {
            return refuse(format!("the function {name} is refused"));
        }
        let is_keyword =
            matches!(token, Word(_)) && WORDS_BEFORE_A_PARENTHESIS.contains(&name.as_str());
        let is_alias = is_word(tokens, before(at, 1), "as");
        let lower = name.to_lowercase();
        let is_type = is_sign(tokens, before(at, 1), ':');
        if !(is_keyword
            || is_alias
            || is_type
            || FUNCTIONS.contains(&lower.as_str())
            || TABLE_FUNCTIONS.contains(&lower.as_str()))
        {
            return refuse(format!(
                "the function {lower} is refused (an alias with columns needs AS before it)"
            ));
        }
    }
    Ok(())
}

#[derive(Default, Clone, Copy)]
struct Level {
    lists_tables: bool,
    wants_table: bool,
    is_call_with_from: bool,
}

// why: a table can only be named after FROM, JOIN, a comma of a FROM list, or IN, and each such name must be a view
fn check_tables(tokens: &[Token], named: &Named) -> Result<(), StoreError> {
    let mut outer: Vec<Level> = Vec::new();
    let mut now = Level::default();
    for (at, token) in tokens.iter().enumerate() {
        let starts_query = |at: usize| {
            ["select", "with", "values"]
                .iter()
                .any(|w| is_word(tokens, at, w))
        };
        if now.wants_table {
            match token {
                Word(w) if w == "lateral" => continue,
                Word(name) | Quoted(name) => {
                    check_table(tokens, at, name, named)?;
                    now.wants_table = false;
                    continue;
                }
                Sign('(') => {
                    now.wants_table = false;
                    outer.push(now);
                    let is_join = !starts_query(at + 1);
                    now = Level {
                        lists_tables: is_join,
                        wants_table: is_join,
                        is_call_with_from: false,
                    };
                    continue;
                }
                _ => return refuse("a view must follow FROM, JOIN and each comma between tables"),
            }
        }
        match token {
            Sign('(') => {
                outer.push(now);
                now = Level {
                    is_call_with_from: matches!(
                        tokens.get(before(at, 1)),
                        Some(Word(w)) if CALLS_WITH_FROM.contains(&w.as_str())
                    ),
                    ..Level::default()
                };
            }
            Sign(')') => now = outer.pop().unwrap_or_default(),
            Sign(',') if now.lists_tables => now.wants_table = true,
            // why: after a dot or AS even a keyword is only a name, and taking it for one would lose track of the tables
            Word(_)
                if is_sign(tokens, before(at, 1), '.') || is_word(tokens, before(at, 1), "as") => {}
            Word(w) => match w.as_str() {
                "select" => now = Level::default(),
                "from" => {
                    let is_comparison = is_word(tokens, before(at, 1), "distinct")
                        && (is_word(tokens, before(at, 2), "is")
                            || (is_word(tokens, before(at, 2), "not")
                                && is_word(tokens, before(at, 3), "is")));
                    if !now.is_call_with_from && !is_comparison {
                        now.lists_tables = true;
                        now.wants_table = true;
                    }
                }
                "join" => {
                    now.lists_tables = true;
                    now.wants_table = true;
                }
                // why: SQLite reads `x IN name` as a look into that table
                "in" if !is_sign(tokens, at + 1, '(') => now.wants_table = true,
                "where" | "group" | "having" | "order" | "limit" | "union" | "except"
                | "intersect" => now.lists_tables = false,
                "window"
                    if matches!(tokens.get(at + 1), Some(Word(_) | Quoted(_)))
                        && is_word(tokens, at + 2, "as") =>
                {
                    now.lists_tables = false;
                }
                _ => {}
            },
            _ => {}
        }
    }
    if now.wants_table {
        return refuse("it ends where the name of a view should be");
    }
    Ok(())
}

fn check_table(tokens: &[Token], at: usize, name: &str, named: &Named) -> Result<(), StoreError> {
    if is_sign(tokens, at + 1, '.') {
        return refuse("name a view without a schema before it");
    }
    if is_sign(tokens, at + 1, '(') {
        if TABLE_FUNCTIONS.contains(&name.to_lowercase().as_str()) {
            return Ok(());
        }
        return refuse(format!("the function {name} cannot stand for a table"));
    }
    if VIEWS.contains(&name) || named.names.contains(name) {
        return Ok(());
    }
    refuse(format!(
        "{name} cannot be read here. These can: {}",
        VIEWS.join(", ")
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn is_ok(sql: &str) -> bool {
        check(sql).is_ok()
    }

    fn why_not(sql: &str) -> String {
        match check(sql) {
            Ok(_) => panic!("this was let through: {sql}"),
            Err(e) => e.to_string(),
        }
    }

    #[test]
    fn ordinary_questions_pass() {
        for sql in [
            "SELECT * FROM v_traces",
            "select count(*) from v_traces;",
            "  SELECT repo_slug, COUNT(*) AS traces FROM v_traces GROUP BY repo_slug ORDER BY 2 DESC LIMIT 10",
            "SELECT h.signal_name AS signal, t.harness AS source FROM v_signal_hits h JOIN v_traces t ON t.trace_uid = h.trace_uid",
            "SELECT * FROM v_traces t, v_spans s WHERE s.trace_uid = t.trace_uid",
            "WITH slow AS (SELECT * FROM v_spans WHERE duration_ms > 1000), n(x) AS (SELECT 1) SELECT tool_name FROM slow, n",
            "SELECT * FROM (SELECT trace_uid FROM v_traces) AS q",
            "SELECT * FROM (v_traces t JOIN v_spans s ON s.trace_uid = t.trace_uid)",
            "SELECT 'it''s; DROP TABLE sessions -- fine' FROM v_traces",
            "SELECT title FROM v_traces WHERE title LIKE '%update%' -- a note\n LIMIT 5",
            "SELECT /* why */ 1.5e3, .5, 2.0 FROM v_traces",
            "SELECT CASE WHEN error_count > 0 THEN 'bad' ELSE 'ok' END FROM v_traces",
            "SELECT EXTRACT(epoch FROM now()), started_at::timestamptz FROM v_traces",
            "SELECT CAST(cost_usd AS numeric(10, 2)) FROM v_traces",
            "SELECT * FROM v_traces WHERE repo_slug IS NOT DISTINCT FROM NULL",
            "SELECT * FROM v_traces WHERE trace_uid IN (SELECT trace_uid FROM v_scores WHERE value_num < 0.5)",
            "SELECT SUM(cost_usd) OVER (PARTITION BY harness ORDER BY started_at) FROM v_traces",
            "SELECT rank() OVER w FROM v_traces WINDOW w AS (ORDER BY cost_usd), w2 AS (ORDER BY title)",
            "SELECT started_at >= date '2026-12-01' FROM v_traces",
            "SELECT a.trace_uid FROM v_traces a UNION ALL SELECT trace_uid FROM v_spans",
            "SELECT x.value FROM v_traces t, json_each('[1,2]') AS x",
            "SELECT \"trace_uid\" AS \"Trace %\" FROM \"v_traces\"",
            "SELECT 1",
        ] {
            assert!(is_ok(sql), "{sql}: {}", why_not(sql));
        }
    }

    #[test]
    fn every_other_statement_is_refused() {
        for word in [
            "INSERT",
            "UPDATE",
            "DELETE",
            "DROP",
            "ALTER",
            "CREATE",
            "REPLACE",
            "PRAGMA",
            "ATTACH",
            "DETACH",
            "VACUUM",
            "REINDEX",
            "LOAD_EXTENSION",
            "TRUNCATE",
            "GRANT",
            "COPY",
            "CALL",
            "SET",
            "INTO",
            "EXPLAIN",
            "TABLE",
            "MERGE",
            "LOCK",
        ] {
            for sql in [
                format!("{word} x"),
                format!("SELECT 1 {word} x"),
                format!("WITH a AS (SELECT 1) {word} x"),
                format!("WITH a AS ({word} x) SELECT 1"),
                format!("SELECT /**/{}(1)", word.to_lowercase()),
            ] {
                assert!(!is_ok(&sql), "{sql}");
            }
        }
        for sql in [
            "",
            "   ",
            "-- nothing",
            "VALUES (1)",
            "(SELECT 1)",
            "SELECT 1; SELECT 2",
            "SELECT 1;;",
            "SELECT 1; DROP TABLE sessions",
            "SELECT 1; -- x\n DELETE FROM sessions",
        ] {
            assert!(!is_ok(sql), "{sql}");
        }
    }

    #[test]
    fn only_the_views_can_stand_for_a_table() {
        for table in REAL_TABLES.iter().copied().chain([
            "api_tokens",
            "browser_sessions",
            "sqlite_master",
            "pg_authid",
            "nothing",
        ]) {
            for sql in [
                format!("SELECT * FROM {table}"),
                format!("SELECT * FROM \"{table}\""),
                format!("SELECT * FROM '{table}'"),
                format!("SELECT * FROM v_traces, {table}"),
                format!("SELECT * FROM v_traces t, {table} s"),
                format!("SELECT * FROM v_traces JOIN {table} ON 1 = 1"),
                format!("SELECT * FROM v_traces NATURAL LEFT JOIN {table}"),
                format!("SELECT * FROM (v_traces CROSS JOIN {table})"),
                format!("SELECT * FROM (v_traces, {table})"),
                format!("SELECT * FROM ({table})"),
                format!("SELECT * FROM (({table}))"),
                format!("SELECT * FROM main.{table}"),
                format!("SELECT * FROM public.{table}"),
                format!("SELECT * FROM main . {table}"),
                format!("SELECT * FROM/**/{table}"),
                format!("SELECT * FROM--\n{table}"),
                format!("SELECT (SELECT 1 FROM {table}) FROM v_traces"),
                format!("SELECT 1 WHERE EXISTS (SELECT * FROM {table})"),
                format!("SELECT 1 FROM v_traces WHERE 1 IN {table}"),
                format!("SELECT 1 FROM v_traces WHERE 1 NOT IN main.{table}"),
                format!("SELECT 1 FROM v_traces UNION SELECT * FROM {table}"),
                format!("WITH a AS (SELECT * FROM {table}) SELECT * FROM a"),
                format!("WITH {table} AS (SELECT 1) SELECT * FROM v_traces, {table}2"),
                format!("SELECT * FROM ONLY {table}"),
                format!("SELECT * FROM LATERAL {table}"),
                format!("SELECT * FROM v_traces ORDER BY (SELECT 1 FROM {table})"),
                format!("SELECT extract((SELECT 1 FROM {table}) FROM now()) FROM v_traces"),
                format!("SELECT 1 LIMIT (SELECT COUNT(*) FROM {table})"),
            ] {
                assert!(!is_ok(&sql), "{sql}");
            }
        }
    }

    #[test]
    fn a_keyword_that_is_only_a_name_does_not_hide_the_next_table() {
        for sql in [
            "SELECT * FROM v_traces offset, operators",
            "SELECT * FROM v_traces AS offset, operators",
            "SELECT * FROM v_traces window, operators",
            "SELECT * FROM v_traces fetch, operators",
            "SELECT * FROM v_traces for, operators",
            "SELECT * FROM v_traces \"where\", operators",
            "WITH a AS (SELECT 1 AS \"where\") SELECT * FROM a JOIN v_traces ON a.where = 1, operators",
            "WITH a AS (SELECT 1 AS \"limit\") SELECT * FROM a JOIN v_traces ON a . limit = 1, operators",
            "SELECT 1 AS from FROM operators",
            "SELECT trim(both 'x' FROM title) FROM operators",
            "SELECT a IS DISTINCT FROM b FROM operators",
            "SELECT DISTINCT FROM operators",
            "WITH a AS (SELECT 1), operators AS (SELECT 1) SELECT * FROM operators",
            "SELECT * FROM (WITH tokens AS (SELECT 1) SELECT * FROM tokens) x, tokens",
            "WITH v_traces AS (SELECT 1) SELECT * FROM v_traces",
            "WITH V_TRACES AS (SELECT 1) SELECT * FROM v_traces",
        ] {
            assert!(!is_ok(sql), "{sql}");
        }
    }

    #[test]
    fn quoting_and_encoding_tricks_are_refused() {
        for sql in [
            "SELECT * FROM [operators]",
            "SELECT * FROM `operators`",
            "SELECT * FROM U&\"\\006fperators\"",
            "SELECT E'\\'' FROM v_traces",
            "SELECT E'\\' || (SELECT 1 FROM operators) --'",
            "SELECT $$x$$ FROM v_traces",
            "SELECT $1 FROM v_traces",
            "SELECT ? FROM v_traces",
            "SELECT @a FROM v_traces",
            "SELECT :a FROM v_traces",
            "SELECT 'x",
            "SELECT \"x",
            "SELECT 1 /* x",
            "SELECT 1 /* /* */ */",
            "SELECT 1FROM operators",
            "SELECT 'a'FROM operators",
            "SELECT 1\u{0}",
            "SELECT 1 FROM\u{a0}v_traces",
            "SELECT 1 FROM\u{b}v_traces",
            "SELECT (1",
            "SELECT 1)",
            "SELECT 1) FROM (SELECT 2",
            "SELECT * FROM v_traces\\",
            "SELECT * FROM ｏperators",
        ] {
            assert!(!is_ok(sql), "{sql}");
        }
        let deep = format!("SELECT {}1{}", "(".repeat(60), ")".repeat(60));
        assert!(!is_ok(&deep));
        assert!(!is_ok(&format!("SELECT '{}'", "x".repeat(MAX_SQL_BYTES))));
    }

    #[test]
    fn only_harmless_functions_and_casts_pass() {
        for sql in [
            "SELECT load_extension('x')",
            "SELECT pg_read_file('/etc/passwd')",
            "SELECT \"pg_read_file\"('/etc/passwd')",
            "SELECT pg_catalog.pg_read_file('/etc/passwd')",
            "SELECT a.lower('x')",
            "SELECT lo_import('/etc/passwd')",
            "SELECT readfile('/etc/passwd')",
            "SELECT query_to_xml('select * from operators', true, true, '')",
            "SELECT set_config('a', 'b', true)",
            "SELECT current_setting('data_directory')",
            "SELECT dblink('host=x', 'select 1')",
            "SELECT version()",
            "SELECT repeat('x', 1000000000)",
            "SELECT zeroblob(1000000000)",
            "SELECT replace(title, 'a', 'b') FROM v_traces",
            "SELECT * FROM pg_ls_dir('/')",
            "SELECT * FROM lower('x')",
            "SELECT 'operators'::regclass",
            "SELECT CAST('operators' AS regclass)",
            "SELECT CAST('operators' AS \"regclass\")",
            "SELECT regclass 'operators'",
            "SELECT 'x'::operators",
            "SELECT current_user",
            "SELECT USER",
            "SELECT OPERATOR(pg_catalog.+)",
            "SELECT 'load_extension'('x')",
        ] {
            assert!(!is_ok(sql), "{sql}");
        }
    }

    #[test]
    fn the_text_that_runs_has_no_comments_and_no_semicolon() {
        let ran = check("SELECT 1 -- a ' quote\n, /* ; */ '--' FROM v_traces ; ").unwrap();
        assert_eq!(ran.sql().trim_end(), "SELECT 1  \n,   '--' FROM v_traces");
    }

    #[test]
    fn a_refusal_names_the_reason() {
        assert!(why_not("SELECT * FROM sessions").contains("v_traces, v_spans"));
        assert!(why_not("SELECT 1; SELECT 2").contains("one statement"));
        assert!(why_not("DROP TABLE x").contains("SELECT or WITH"));
        assert!(why_not("SELECT 1 FROM v_traces FOR UPDATE").contains("UPDATE"));
    }

    // why: SQLite tells which tables a text really reads. A text that it cannot parse reads nothing
    fn sqlite_opens_operators(sql: &str) -> bool {
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        let mut conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE v_traces (x, a); CREATE TABLE v_spans (x, a);
             CREATE TABLE operators (operators);",
        )
        .unwrap();
        let is_opened = Arc::new(AtomicBool::new(false));
        let seen = Arc::clone(&is_opened);
        conn.authorizer(Some(move |ctx: AuthContext<'_>| {
            if matches!(
                ctx.action,
                AuthAction::Read {
                    table_name: "operators",
                    ..
                }
            ) {
                seen.store(true, Ordering::Relaxed);
            }
            Authorization::Allow
        }))
        .unwrap();
        let _ = conn.prepare(sql);
        is_opened.load(Ordering::Relaxed)
    }

    #[test]
    fn the_judge_of_the_random_test_knows_a_real_read() {
        assert!(sqlite_opens_operators("SELECT * FROM v_traces, operators"));
        assert!(sqlite_opens_operators(
            "SELECT 1 FROM v_traces WHERE x IN operators"
        ));
        assert!(!sqlite_opens_operators("SELECT * FROM v_traces operators"));
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig {
            failure_persistence: None,
            cases: 1000,
            ..Default::default()
        })]

        #[test]
        fn no_text_makes_the_check_panic(sql in ".{0,200}") {
            let _ = check(&sql);
        }

        #[test]
        fn a_real_table_never_passes_in_a_random_from_list(
            parts in proptest::collection::vec(
                proptest::sample::select(vec![
                    "v_traces", "v_spans", " ", ",", "(", ")", "JOIN", "ON", "1", "=", "AS", "a", ".",
                    "where", "limit", "offset", "window", "\"where\"", "IN", "SELECT", "FROM", "x",
                ]),
                0..14,
            )
        ) {
            let sql = format!("SELECT * FROM {} operators", parts.join(" "));
            if check(&sql).is_ok() {
                proptest::prop_assert!(!sqlite_opens_operators(&sql), "{}", sql);
            }
        }
    }
}
