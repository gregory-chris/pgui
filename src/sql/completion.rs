use std::{collections::BTreeMap, ops::Range};

#[derive(Default, Debug, Clone)]
pub struct Catalog {
    pub search_path: Vec<String>,
    pub relations: Vec<Relation>,
}

#[derive(Default, Debug, Clone)]
pub struct Relation {
    pub schema: String,
    pub name: String,
    pub columns: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Suggestion {
    pub label: String,
    pub replacement: String,
    pub range: Range<usize>,
}

// PostgreSQL reserved words and non-unreserved words that can need quoting as identifiers.
const QUOTED_WORDS: &str = "all analyse analyze and any array as asc asymmetric authorization
    between bigint binary bit boolean both case cast char character check coalesce collate
    collation column concurrently constraint create cross current_catalog current_date
    current_role current_schema current_time current_timestamp current_user dec decimal default
    deferrable desc distinct do else end except exists extract false fetch float for foreign
    freeze from full grant greatest group grouping having ilike in initially inner inout int
    integer intersect interval into is isnull join lateral leading least left like limit
    localtime localtimestamp national natural nchar none normalize not notnull null nullif
    numeric offset on only or order out outer overlaps overlay placing position precision
    primary real references returning right row select session_user setof similar smallint
    some substring symmetric system_user table tablesample then time timestamp to trailing
    treat trim true union unique user using values varchar variadic verbose when where window
    with xmlattributes xmlconcat xmlelement xmlexists xmlforest xmlnamespaces xmlparse xmlpi
    xmlroot xmlserialize xmltable";

const COMMANDS: &[&str] = &[
    "ALTER", "ANALYZE", "BEGIN", "CALL", "COMMENT", "COMMIT", "COPY", "CREATE", "DELETE", "DROP",
    "EXPLAIN", "GRANT", "INSERT", "MERGE", "REFRESH", "RESET", "REVOKE", "ROLLBACK", "SELECT",
    "SET", "SHOW", "TABLE", "TRUNCATE", "UPDATE", "VACUUM", "VALUES", "WITH",
];
const EXPRESSION: &[&str] = &[
    "CASE",
    "CAST",
    "CURRENT_DATE",
    "CURRENT_TIME",
    "CURRENT_TIMESTAMP",
    "CURRENT_USER",
    "EXISTS",
    "FALSE",
    "NOT",
    "NULL",
    "TRUE",
];
const AFTER_EXPRESSION: &[&str] = &[
    "AND",
    "BETWEEN",
    "ILIKE",
    "IN",
    "IS",
    "LIKE",
    "NOT",
    "OR",
    "SIMILAR TO",
];
const AFTER_SOURCE: &[&str] = &[
    "AS",
    "CROSS JOIN",
    "FULL JOIN",
    "GROUP BY",
    "HAVING",
    "INNER JOIN",
    "JOIN",
    "LEFT JOIN",
    "LIMIT",
    "OFFSET",
    "ORDER BY",
    "RIGHT JOIN",
    "TABLESAMPLE",
    "WHERE",
];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Word,
    Quoted(bool),
    Opaque,
    Symbol(u8),
    Group(usize),
}

struct Token<'a> {
    kind: Kind,
    text: &'a str,
    range: Range<usize>,
}

impl Token<'_> {
    fn keyword(&self, word: &str) -> bool {
        self.kind == Kind::Word && self.text.eq_ignore_ascii_case(word)
    }

    fn symbol(&self, symbol: u8) -> bool {
        self.kind == Kind::Symbol(symbol)
    }

    fn name(&self) -> Option<String> {
        match self.kind {
            Kind::Word => Some(self.text.to_ascii_lowercase()),
            Kind::Quoted(true) => Some(self.text[1..self.text.len() - 1].replace("\"\"", "\"")),
            _ => None,
        }
    }
}

#[derive(Default)]
struct Group {
    parent: Option<(usize, usize)>,
    tokens: Vec<usize>,
    open: usize,
    close: Option<usize>,
}

struct Lexed<'a> {
    tokens: Vec<Token<'a>>,
    groups: Vec<Group>,
    suppressed: bool,
    suppressed_boundary: bool,
}

fn name_start(byte: u8) -> bool {
    byte.is_ascii_alphabetic() || byte == b'_' || !byte.is_ascii()
}

fn name_continue(byte: u8) -> bool {
    name_start(byte) || byte.is_ascii_digit() || byte == b'$'
}

fn quoted_end(bytes: &[u8], mut i: usize, quote: u8, escapes: bool) -> (usize, bool) {
    while let Some(&byte) = bytes.get(i) {
        i += 1;
        if escapes && byte == b'\\' {
            i = (i + 1).min(bytes.len());
        } else if byte == quote {
            if bytes.get(i) != Some(&quote) {
                return (i, true);
            }
            i += 1;
        }
    }
    (i, false)
}

fn dollar_tag(bytes: &[u8], start: usize) -> Option<usize> {
    let mut i = start + 1;
    if bytes.get(i) == Some(&b'$') {
        return Some(i + 1);
    }
    if !bytes.get(i).copied().is_some_and(name_start) {
        return None;
    }
    while bytes.get(i).is_some_and(|&b| b != b'$' && name_continue(b)) {
        i += 1;
    }
    (bytes.get(i) == Some(&b'$')).then_some(i + 1)
}

fn lex(sql: &str, caret: usize, standard_strings: bool) -> Lexed<'_> {
    let bytes = sql.as_bytes();
    let mut result = Lexed {
        tokens: Vec::new(),
        groups: vec![Group::default()],
        suppressed: false,
        suppressed_boundary: false,
    };
    let mut group = 0;
    let mut i = 0;
    while i < bytes.len() {
        let start = i;
        let b = bytes[i];
        i += 1;
        let mut closed = true;
        let mut comment = false;
        let kind = match b {
            b if b.is_ascii_whitespace() => continue,
            b'-' if bytes.get(i) == Some(&b'-') => {
                i += 1;
                while bytes.get(i).is_some_and(|b| !matches!(b, b'\r' | b'\n')) {
                    i += 1;
                }
                comment = true;
                closed = false;
                Kind::Opaque
            }
            b'/' if bytes.get(i) == Some(&b'*') => {
                i += 1;
                let mut depth = 1;
                while i < bytes.len() && depth > 0 {
                    match bytes.get(i..i + 2) {
                        Some(b"/*") => {
                            depth += 1;
                            i += 2;
                        }
                        Some(b"*/") => {
                            depth -= 1;
                            i += 2;
                        }
                        _ => i += 1,
                    }
                }
                comment = true;
                closed = depth == 0;
                Kind::Opaque
            }
            b'\'' => {
                (i, closed) = quoted_end(bytes, i, b'\'', !standard_strings);
                Kind::Opaque
            }
            b'"' => {
                (i, closed) = quoted_end(bytes, i, b'"', false);
                Kind::Quoted(closed)
            }
            b'$' => {
                if let Some(tag_end) = dollar_tag(bytes, start) {
                    if let Some(offset) = sql[tag_end..].find(&sql[start..tag_end]) {
                        i = tag_end + offset + tag_end - start;
                    } else {
                        i = bytes.len();
                        closed = false;
                    }
                    Kind::Opaque
                } else {
                    Kind::Symbol(b)
                }
            }
            b'(' => {
                let child = result.groups.len();
                result.groups.push(Group {
                    parent: Some((group, result.tokens.len())),
                    open: start,
                    ..Group::default()
                });
                Kind::Group(child)
            }
            b')' if group != 0 => {
                result.groups[group].close = Some(start);
                if let Some((parent, token)) = result.groups[group].parent {
                    result.tokens[token].range.end = i;
                    group = parent;
                }
                continue;
            }
            b if name_start(b) => {
                let string_prefix = match (b.to_ascii_lowercase(), bytes.get(i..i + 2)) {
                    (b'u', Some(b"&'")) => Some((i + 2, false)),
                    _ if bytes.get(i) == Some(&b'\'')
                        && matches!(b, b'e' | b'E' | b'b' | b'B' | b'x' | b'X' | b'n' | b'N') =>
                    {
                        Some((i + 1, b.eq_ignore_ascii_case(&b'e')))
                    }
                    _ => None,
                };
                if let Some((content, escapes)) = string_prefix {
                    (i, closed) = quoted_end(bytes, content, b'\'', escapes);
                    Kind::Opaque
                } else {
                    while bytes.get(i).copied().is_some_and(name_continue) {
                        i += 1;
                    }
                    Kind::Word
                }
            }
            _ => Kind::Symbol(b),
        };
        if kind == Kind::Opaque && start < caret && (caret < i || (!closed && caret == i)) {
            result.suppressed = true;
        }
        if kind == Kind::Opaque && start == caret {
            result.suppressed_boundary = true;
        }
        if comment {
            continue;
        }
        result.groups[group].tokens.push(result.tokens.len());
        result.tokens.push(Token {
            kind,
            text: &sql[start..i],
            range: start..i,
        });
        if let Kind::Group(child) = kind {
            group = child;
        }
    }
    result
}

type Tokens<'a> = [&'a Token<'a>];

impl<'a> Lexed<'a> {
    fn items(&self, group: usize) -> Vec<&Token<'a>> {
        self.groups[group]
            .tokens
            .iter()
            .map(|&i| &self.tokens[i])
            .collect()
    }

    fn group_at(&self, caret: usize) -> usize {
        self.groups
            .iter()
            .rposition(|group| group.open < caret && group.close.is_none_or(|close| caret <= close))
            .unwrap_or(0)
    }
}

fn keyword(token: Option<&&Token<'_>>, choices: &[&str]) -> bool {
    token.is_some_and(|token| choices.iter().any(|word| token.keyword(word)))
}

fn blank_line(gap: &str) -> bool {
    let mut lines = gap.split('\n');
    lines.next();
    let mut lines = lines.peekable();
    while let Some(line) = lines.next() {
        if lines.peek().is_some() && line.trim_matches([' ', '\t', '\r']).is_empty() {
            return true;
        }
    }
    false
}

fn statement<'a>(sql: &str, tokens: &'a Tokens<'a>, caret: usize) -> &'a Tokens<'a> {
    let mut start = 0;
    let mut previous_end = 0;
    for (i, token) in tokens.iter().enumerate() {
        if token.symbol(b';') {
            if caret <= token.range.start {
                return &tokens[start..i];
            }
            start = i + 1;
        } else if i > start
            && keyword(Some(token), COMMANDS)
            && blank_line(&sql[previous_end..token.range.start])
            && !keyword(
                tokens.get(i - 1),
                &["ALL", "AS", "DISTINCT", "EXCEPT", "INTERSECT", "UNION"],
            )
            && !(token.keyword("SELECT")
                && keyword(tokens.get(start), &["INSERT", "EXPLAIN", "CREATE"])
                && !tokens[start..i].iter().any(|t| t.keyword("SELECT")))
            && !(token.keyword("SET")
                && keyword(tokens.get(start), &["UPDATE"])
                && !tokens[start..i].iter().any(|t| t.keyword("SET")))
            && !(token.keyword("VALUES")
                && keyword(tokens.get(start), &["INSERT"])
                && !tokens[start..i].iter().any(|t| t.keyword("VALUES")))
            && !with_header(&tokens[start..i])
        {
            if caret < token.range.start {
                return &tokens[start..i];
            }
            start = i;
        }
        previous_end = token.range.end;
    }
    &tokens[start..]
}

fn with_header(tokens: &Tokens<'_>) -> bool {
    keyword(tokens.first(), &["WITH"]) && split_with(tokens).1 == tokens.len()
}

struct Cte {
    name: String,
    columns: Option<usize>,
    body: usize,
}

fn identifier(token: Option<&&Token<'_>>) -> Option<String> {
    let token = token?;
    if token.kind == Kind::Word
        && (QUOTED_WORDS
            .split_ascii_whitespace()
            .any(|word| token.keyword(word)))
    {
        return None;
    }
    token.name()
}

fn split_with(tokens: &Tokens<'_>) -> (Vec<Cte>, usize) {
    let mut definitions = Vec::new();
    if !keyword(tokens.first(), &["WITH"]) {
        return (definitions, 0);
    }
    let mut i = if keyword(tokens.get(1), &["RECURSIVE"]) {
        2
    } else {
        1
    };
    while let Some(name) = identifier(tokens.get(i)) {
        i += 1;
        let columns = tokens.get(i).and_then(|token| match token.kind {
            Kind::Group(group) => Some(group),
            _ => None,
        });
        i += usize::from(columns.is_some());
        if !keyword(tokens.get(i), &["AS"]) {
            break;
        }
        i += 1;
        if keyword(tokens.get(i), &["NOT"]) {
            i += 1;
        }
        if keyword(tokens.get(i), &["MATERIALIZED"]) {
            i += 1;
        }
        let Some(Kind::Group(body)) = tokens.get(i).map(|token| token.kind) else {
            break;
        };
        definitions.push(Cte {
            name,
            columns,
            body,
        });
        i += 1;
        if !tokens.get(i).is_some_and(|token| token.symbol(b',')) {
            return (definitions, i);
        }
        i += 1;
    }
    (definitions, tokens.len())
}

fn column_list(lexed: &Lexed<'_>, group: usize) -> Vec<String> {
    let items = lexed.items(group);
    items
        .split(|token| token.symbol(b','))
        .map_while(|part| identifier(part.first()))
        .collect()
}

fn output_column(tokens: &Tokens<'_>) -> Option<String> {
    let len = tokens.len();
    let last = identifier(tokens.last())?;
    if len == 1
        || keyword(tokens.get(len.saturating_sub(2)), &["AS"])
        || tokens.windows(2).all(|pair| {
            pair[0].symbol(b'.') != pair[1].symbol(b'.')
                && (pair[0].name().is_some() || pair[0].symbol(b'.'))
                && (pair[1].name().is_some() || pair[1].symbol(b'.'))
        })
    {
        return Some(last);
    }
    let (expression, _) = tokens.split_at(len - 1);
    (expression.len() == 1 || matches!(expression.last().map(|t| t.kind), Some(Kind::Group(_))))
        .then_some(last)
}

fn outputs(lexed: &Lexed<'_>, group: usize) -> Vec<String> {
    let tokens = lexed.items(group);
    let (_, start) = split_with(&tokens);
    let tokens = &tokens[start..];
    let mut projection = if keyword(tokens.first(), &["SELECT"]) {
        let end = tokens
            .iter()
            .position(|t| {
                keyword(
                    Some(t),
                    &[
                        "FROM",
                        "WHERE",
                        "GROUP",
                        "HAVING",
                        "WINDOW",
                        "ORDER",
                        "LIMIT",
                        "OFFSET",
                        "FETCH",
                        "FOR",
                        "UNION",
                        "INTERSECT",
                        "EXCEPT",
                    ],
                )
            })
            .unwrap_or(tokens.len());
        &tokens[1..end]
    } else if let Some(returning) = tokens.iter().position(|t| t.keyword("RETURNING")) {
        &tokens[returning + 1..]
    } else {
        return Vec::new();
    };
    if keyword(projection.first(), &["ALL", "DISTINCT"]) {
        let skip = if keyword(projection.get(1), &["ON"])
            && matches!(projection.get(2).map(|t| t.kind), Some(Kind::Group(_)))
        {
            3
        } else {
            1
        };
        projection = &projection[skip..];
    }
    projection
        .split(|token| token.symbol(b','))
        .filter_map(output_column)
        .collect()
}

fn cte_columns(lexed: &Lexed<'_>, cte: &Cte) -> Vec<String> {
    if let Some(group) = cte.columns {
        let mut names = column_list(lexed, group);
        let columns = outputs(lexed, cte.body);
        names.extend(columns.into_iter().skip(names.len()));
        names
    } else {
        outputs(lexed, cte.body)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Clause {
    Command,
    Projection,
    Relation,
    AfterRelation,
    Predicate,
    Grouping,
    Ordering,
    Assignment,
    Value,
    Returning,
    InsertTail,
    InsertColumns,
    Other,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Command {
    Select,
    Update,
    Insert,
    Delete,
    Table,
    Other,
}

fn command(token: Option<&&Token<'_>>) -> Command {
    [
        ("SELECT", Command::Select),
        ("UPDATE", Command::Update),
        ("INSERT", Command::Insert),
        ("DELETE", Command::Delete),
        ("TABLE", Command::Table),
    ]
    .into_iter()
    .find_map(|(word, command)| keyword(token, &[word]).then_some(command))
    .unwrap_or(Command::Other)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BindingKind {
    Target,
    Source,
}

struct Binding {
    kind: BindingKind,
    schema: Option<String>,
    relation: Option<String>,
    alias: Option<String>,
    derived: Option<usize>,
    output_aliases: Option<usize>,
}

impl Binding {
    fn qualifier(&self) -> Option<&str> {
        self.alias.as_deref().or(self.relation.as_deref())
    }

    fn schema<'a>(&'a self, catalog: &'a Catalog, ctes: &[Cte]) -> Option<&'a str> {
        self.schema.as_deref().or_else(|| {
            let name = self.relation.as_deref()?;
            if ctes.iter().any(|cte| cte.name == name) {
                return None;
            }
            resolve_relation(catalog, None, name).map(|relation| relation.schema.as_str())
        })
    }

    fn matches(&self, qualifiers: &[String], catalog: &Catalog, ctes: &[Cte]) -> bool {
        match qualifiers {
            [] => true,
            [name] => self.qualifier() == Some(name),
            [schema, name] if self.alias.is_none() && self.qualifier() == Some(name) => {
                self.schema(catalog, ctes) == Some(schema)
            }
            _ => false,
        }
    }

    fn columns(&self, lexed: &Lexed<'_>, catalog: &Catalog, ctes: &[Cte]) -> Vec<String> {
        let names = if let Some(group) = self.derived {
            outputs(lexed, group)
        } else if let Some(name) = self.relation.as_deref() {
            if let Some(cte) = ctes
                .iter()
                .find(|cte| self.schema.is_none() && cte.name == name)
            {
                cte_columns(lexed, cte)
            } else {
                resolve_relation(catalog, self.schema.as_deref(), name)
                    .map(|relation| relation.columns.clone())
                    .unwrap_or_default()
            }
        } else {
            Vec::new()
        };
        if let Some(group) = self.output_aliases {
            let mut alias_names = column_list(lexed, group);
            alias_names.extend(names.into_iter().skip(alias_names.len()));
            alias_names
        } else {
            names
        }
    }
}

fn resolve_relation<'a>(
    catalog: &'a Catalog,
    schema: Option<&str>,
    name: &str,
) -> Option<&'a Relation> {
    let find = |schema: &str| {
        catalog
            .relations
            .iter()
            .find(|relation| relation.schema == schema && relation.name == name)
    };
    match schema {
        Some(schema) => find(schema),
        None => catalog.search_path.iter().find_map(|schema| find(schema)),
    }
}

fn parse_binding(tokens: &Tokens<'_>, kind: BindingKind) -> (Binding, usize) {
    let mut binding = Binding {
        kind,
        schema: None,
        relation: None,
        alias: None,
        derived: None,
        output_aliases: None,
    };
    let mut i = 0;
    while keyword(tokens.get(i), &["LATERAL", "ONLY"]) {
        i += 1;
    }
    if let Some(Kind::Group(group)) = tokens.get(i).map(|token| token.kind) {
        binding.derived = Some(group);
        i += 1;
    } else if let Some(name) = identifier(tokens.get(i)) {
        i += 1;
        if tokens.get(i).is_some_and(|t| t.symbol(b'.')) {
            binding.schema = Some(name);
            binding.relation = identifier(tokens.get(i + 1));
            i += 1 + usize::from(binding.relation.is_some());
        } else {
            binding.relation = Some(name);
        }
        if kind == BindingKind::Source
            && matches!(tokens.get(i).map(|t| t.kind), Some(Kind::Group(_)))
        {
            // A table function's output is unknown unless it has an explicit alias list.
            binding.relation = None;
            i += 1;
        }
    }
    if keyword(tokens.get(i), &["AS"]) {
        i += 1;
    }
    if binding.qualifier().is_some() || binding.derived.is_some() || i > 0 {
        if !keyword(tokens.get(i), &["SET", "OVER", "FILTER"]) {
            binding.alias = identifier(tokens.get(i));
        }
        if binding.alias.is_some() {
            i += 1;
            if kind == BindingKind::Source
                && let Some(Kind::Group(group)) = tokens.get(i).map(|t| t.kind)
            {
                binding.output_aliases = Some(group);
                i += 1;
            }
        }
    }
    (binding, i)
}

struct Scan {
    clause: Clause,
    bindings: Vec<Binding>,
    insert_columns: Option<usize>,
}

fn scan(tokens: &Tokens<'_>) -> Scan {
    let command = command(tokens.first());
    let mut result = Scan {
        clause: Clause::Command,
        bindings: Vec::new(),
        insert_columns: None,
    };
    let mut expected = match command {
        Command::Update => Some(BindingKind::Target),
        Command::Table => Some(BindingKind::Source),
        _ => None,
    };
    let mut in_from = false;
    let mut in_set = false;
    let mut i = 1;
    if let Some(first) = tokens.first() {
        result.clause = match command {
            Command::Select => Clause::Projection,
            Command::Update | Command::Table => Clause::Relation,
            _ if first.keyword("VALUES") => Clause::Value,
            _ => Clause::Other,
        };
    }
    while i <= tokens.len() {
        if let Some(kind) = expected.take() {
            let (binding, consumed) = parse_binding(&tokens[i..], kind);
            let has_relation = binding.relation.is_some()
                || binding.derived.is_some()
                || binding.alias.is_some()
                || (consumed > 0
                    && !keyword(tokens.get(i + consumed - 1), &["ONLY", "LATERAL"])
                    && !tokens.get(i + consumed - 1).is_some_and(|t| t.symbol(b'.')));
            // A bare FROM in an unfinished SELECT does not name a source.
            if command != Command::Select || i < tokens.len() {
                result.bindings.push(binding);
            }
            i += consumed;
            result.clause = if has_relation {
                match (command, kind) {
                    (Command::Insert, BindingKind::Target) => Clause::InsertTail,
                    _ => Clause::AfterRelation,
                }
            } else {
                Clause::Relation
            };
            if command == Command::Insert
                && kind == BindingKind::Target
                && let Some(Kind::Group(group)) = tokens.get(i).map(|t| t.kind)
            {
                result.insert_columns = Some(group);
                i += 1;
            }
        }
        let Some(token) = tokens.get(i) else {
            break;
        };
        if token.keyword("FROM")
            && (matches!(command, Command::Select | Command::Update | Command::Delete)
                || result.clause == Clause::Projection)
            && !(keyword(tokens.get(i - 1), &["DISTINCT"])
                && (keyword(i.checked_sub(2).and_then(|i| tokens.get(i)), &["IS"])
                    || keyword(i.checked_sub(3).and_then(|i| tokens.get(i)), &["IS"])))
        {
            in_from = true;
            in_set = false;
            expected = Some(
                if command == Command::Delete && result.bindings.is_empty() {
                    BindingKind::Target
                } else {
                    BindingKind::Source
                },
            );
        } else if (command == Command::Insert && token.keyword("INTO"))
            || (command == Command::Delete && token.keyword("USING"))
        {
            expected = Some(if command == Command::Insert {
                BindingKind::Target
            } else {
                in_from = true;
                BindingKind::Source
            });
        } else if in_from && (token.keyword("JOIN") || token.symbol(b',')) {
            expected = Some(BindingKind::Source);
        } else if in_from && keyword(Some(token), &["ON", "USING"]) {
            result.clause = Clause::Predicate;
        } else if keyword(Some(token), &["WHERE", "HAVING"]) {
            in_from = false;
            in_set = false;
            result.clause = Clause::Predicate;
        } else if keyword(Some(token), &["GROUP", "ORDER"]) {
            in_from = false;
            in_set = false;
            result.clause = if token.keyword("GROUP") {
                Clause::Grouping
            } else {
                Clause::Ordering
            };
        } else if token.keyword("RETURNING") && command != Command::Select {
            in_from = false;
            in_set = false;
            result.clause = Clause::Returning;
        } else if command == Command::Update && token.keyword("SET") {
            in_set = true;
            result.clause = Clause::Assignment;
        } else if in_set && token.symbol(b',') {
            result.clause = Clause::Assignment;
        } else if in_set && result.clause == Clause::Assignment && token.symbol(b'=') {
            result.clause = Clause::Value;
        } else if command == Command::Insert && keyword(Some(token), &["VALUES", "DEFAULT"]) {
            result.clause = Clause::Other;
        } else if keyword(Some(token), &["LIMIT", "OFFSET", "FETCH", "FOR", "WINDOW"]) {
            in_from = false;
            in_set = false;
            result.clause = Clause::Other;
        }
        i += 1;
    }
    result
}

struct Fragment {
    range: Range<usize>,
    caret: usize,
    prefix: String,
    quoted: bool,
    word: String,
    qualifiers: Vec<String>,
    before: usize,
}

impl Fragment {
    fn at(items: &Tokens<'_>, caret: usize) -> Self {
        let token = items.iter().rev().find(|t| {
            matches!(t.kind, Kind::Word | Kind::Quoted(_))
                && t.range.start <= caret
                && caret <= t.range.end
        });
        let mut fragment = Self {
            range: caret..caret,
            caret,
            prefix: String::new(),
            quoted: false,
            word: String::new(),
            qualifiers: Vec::new(),
            before: caret,
        };
        if let Some(token) = token {
            fragment.range = token.range.clone();
            fragment.before = token.range.start;
            let prefix = &token.text[..caret - token.range.start];
            fragment.quoted = matches!(token.kind, Kind::Quoted(_));
            fragment.prefix = if fragment.quoted {
                let inner = prefix.strip_prefix('"').unwrap_or_default();
                if caret == token.range.end && token.kind == Kind::Quoted(true) {
                    inner
                        .strip_suffix('"')
                        .unwrap_or(inner)
                        .replace("\"\"", "\"")
                } else {
                    inner.replace("\"\"", "\"")
                }
            } else {
                if caret < token.range.end {
                    fragment.word = token.text.to_lowercase();
                }
                prefix.to_lowercase()
            };
        }
        let fragment_start = fragment.before;
        let mut left = items.iter().rev().filter(|t| t.range.end <= fragment_start);
        while let Some(dot) = left.next().filter(|t| t.symbol(b'.')) {
            fragment.before = dot.range.start;
            let Some(token) = left.next() else {
                fragment.qualifiers.push(String::new());
                break;
            };
            let Some(name) = token.name() else {
                fragment.qualifiers.push(String::new());
                break;
            };
            fragment.qualifiers.push(name);
            fragment.before = token.range.start;
        }
        fragment.qualifiers.reverse();
        fragment
    }

    fn matches(&self, name: &str) -> bool {
        if self.quoted {
            name.starts_with(&self.prefix)
        } else {
            name.to_lowercase().starts_with(&self.prefix)
        }
    }

    fn push(
        &self,
        suggestions: &mut Vec<Suggestion>,
        name: &str,
        label: String,
        replacement: String,
    ) {
        // An unquoted suffix may belong to a neighboring identifier.
        let end = if self.quoted || self.word == name.to_lowercase() {
            self.range.end
        } else {
            self.caret
        };
        suggestions.push(Suggestion {
            label,
            replacement,
            range: self.range.start..end,
        });
    }
}

fn quoted(name: &str, force: bool) -> String {
    let mut bytes = name.bytes();
    if !force
        && bytes
            .next()
            .is_some_and(|b| b.is_ascii_lowercase() || b == b'_')
        && bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'$'))
        && !QUOTED_WORDS
            .split_ascii_whitespace()
            .any(|word| word == name)
    {
        name.to_owned()
    } else {
        format!("\"{}\"", name.replace('"', "\"\""))
    }
}

fn ctes_in_scope(lexed: &Lexed<'_>, groups: &[usize], root: &Tokens<'_>, caret: usize) -> Vec<Cte> {
    let mut visible = Vec::new();
    for &group in groups {
        let items = lexed.items(group);
        let items = if group == 0 { root } else { &items };
        let recursive = keyword(items.get(1), &["RECURSIVE"]);
        let (ctes, _) = split_with(items);
        for cte in ctes {
            let body = &lexed.groups[cte.body];
            if (recursive || body.close.is_some_and(|close| close < caret))
                && !visible.iter().any(|seen: &Cte| seen.name == cte.name)
            {
                visible.push(cte);
            }
        }
    }
    visible
}

fn query_branch<'a>(tokens: &'a Tokens<'a>, caret: usize) -> &'a Tokens<'a> {
    let mut start = 0;
    for (i, token) in tokens.iter().enumerate() {
        if keyword(Some(token), &["UNION", "INTERSECT", "EXCEPT"]) {
            if caret <= token.range.start {
                return &tokens[start..i];
            }
            start = i + 1;
            if keyword(tokens.get(start), &["ALL", "DISTINCT"]) {
                start += 1;
            }
        } else if token.keyword("SELECT")
            && i > 0
            && keyword(tokens.first(), &["INSERT", "EXPLAIN"])
            && start == 0
        {
            if caret < token.range.start {
                return &tokens[..i];
            }
            start = i;
        }
    }
    &tokens[start..]
}

fn visible_relations(catalog: &Catalog) -> impl Iterator<Item = &Relation> {
    let mut seen = std::collections::BTreeSet::new();
    catalog
        .search_path
        .iter()
        .flat_map(|schema| {
            catalog
                .relations
                .iter()
                .filter(move |r| r.schema == *schema)
        })
        .filter(move |r| seen.insert(r.name.as_str()))
}

fn add_relations(
    fragment: &Fragment,
    catalog: &Catalog,
    ctes: &[Cte],
    suggestions: &mut Vec<Suggestion>,
) {
    let relations: Vec<_> = match fragment.qualifiers.as_slice() {
        [] => {
            for cte in ctes {
                if fragment.matches(&cte.name) {
                    fragment.push(
                        suggestions,
                        &cte.name,
                        cte.name.clone(),
                        quoted(&cte.name, fragment.quoted),
                    );
                }
            }
            visible_relations(catalog)
                .filter(|relation| !ctes.iter().any(|cte| cte.name == relation.name))
                .collect()
        }
        [schema] => catalog
            .relations
            .iter()
            .filter(|r| r.schema == *schema)
            .collect(),
        _ => return,
    };
    for relation in relations {
        if fragment.matches(&relation.name) {
            fragment.push(
                suggestions,
                &relation.name,
                relation.name.clone(),
                quoted(&relation.name, fragment.quoted),
            );
        }
    }
}

fn add_columns(
    fragment: &Fragment,
    scan: &Scan,
    clause: Clause,
    lexed: &Lexed<'_>,
    catalog: &Catalog,
    ctes: &[Cte],
    suggestions: &mut Vec<Suggestion>,
) {
    if matches!(clause, Clause::Assignment | Clause::InsertColumns)
        && !fragment.qualifiers.is_empty()
    {
        return;
    }
    let mut columns: BTreeMap<String, Vec<&Binding>> = BTreeMap::new();
    for binding in &scan.bindings {
        if !binding.matches(&fragment.qualifiers, catalog, ctes)
            || (matches!(clause, Clause::Assignment | Clause::InsertColumns)
                && binding.kind != BindingKind::Target)
        {
            continue;
        }
        for column in binding.columns(lexed, catalog, ctes) {
            if fragment.matches(&column) {
                columns.entry(column).or_default().push(binding);
            }
        }
    }
    if scan.bindings.is_empty() && fragment.qualifiers.is_empty() {
        for relation in visible_relations(catalog) {
            for column in &relation.columns {
                if fragment.matches(column) {
                    columns.entry(column.clone()).or_default();
                }
            }
        }
    }
    for (column, bindings) in columns {
        let insertion = quoted(&column, fragment.quoted);
        if bindings.len() <= 1 || !fragment.qualifiers.is_empty() {
            fragment.push(suggestions, &column, column.clone(), insertion);
        } else {
            for binding in bindings {
                let Some(name) = binding.qualifier() else {
                    continue;
                };
                let mut qualifier = quoted(name, false);
                let mut display = name.to_owned();
                if scan
                    .bindings
                    .iter()
                    .filter(|other| other.qualifier() == Some(name))
                    .take(2)
                    .count()
                    > 1
                {
                    let Some(schema) = binding
                        .schema(catalog, ctes)
                        .filter(|_| binding.alias.is_none())
                    else {
                        continue;
                    };
                    qualifier = format!("{}.{qualifier}", quoted(schema, false));
                    display = format!("{schema}.{display}");
                }
                fragment.push(
                    suggestions,
                    &column,
                    format!("{column} ({display})"),
                    format!("{qualifier}.{insertion}"),
                );
            }
        }
    }
}

fn add_keywords(
    fragment: &Fragment,
    clause: Clause,
    query: &Tokens<'_>,
    left: &Tokens<'_>,
    local_left: &Tokens<'_>,
    suggestions: &mut Vec<Suggestion>,
) {
    if fragment.quoted || !fragment.qualifiers.is_empty() {
        return;
    }
    let last = local_left.last();
    let starts_expression = last.is_none()
        || keyword(
            last,
            &[
                "SELECT",
                "DISTINCT",
                "ALL",
                "WHERE",
                "HAVING",
                "ON",
                "AND",
                "OR",
                "NOT",
                "BETWEEN",
                "IN",
                "IS",
                "BY",
                "WHEN",
                "THEN",
                "ELSE",
                "RETURNING",
            ],
        )
        || last.is_some_and(|t| {
            matches!(
                t.kind,
                Kind::Symbol(b',' | b'=' | b'<' | b'>' | b'+' | b'-' | b'/' | b'%')
            )
        });
    let mut add = |words: &[&str]| {
        for &word in words {
            if fragment.matches(word) {
                fragment.push(suggestions, word, word.to_owned(), word.to_owned());
            }
        }
    };
    if matches!(clause, Clause::Ordering | Clause::Grouping)
        && keyword(left.last(), &["GROUP", "ORDER"])
    {
        add(&["BY"]);
        return;
    }
    if clause == Clause::AfterRelation {
        if keyword(left.last(), &["CROSS", "INNER", "OUTER"]) {
            add(&["JOIN"]);
            return;
        }
        if keyword(left.last(), &["FULL", "LEFT", "RIGHT"]) {
            add(&["JOIN", "OUTER JOIN"]);
            return;
        }
    }
    match clause {
        Clause::Command => add(COMMANDS),
        Clause::Projection
        | Clause::Predicate
        | Clause::Grouping
        | Clause::Ordering
        | Clause::Value
        | Clause::Returning => {
            if starts_expression {
                add(EXPRESSION);
            } else {
                add(AFTER_EXPRESSION);
            }
            match clause {
                Clause::Projection if left.len() == 1 => add(&["ALL", "DISTINCT"]),
                Clause::Projection if !starts_expression => add(&["AS", "FROM"]),
                Clause::Predicate if !starts_expression => match command(query.first()) {
                    Command::Select => add(&["GROUP BY", "HAVING", "LIMIT", "ORDER BY"]),
                    Command::Update | Command::Delete => add(&["RETURNING"]),
                    _ => {}
                },
                Clause::Ordering if !starts_expression => {
                    add(&["ASC", "DESC", "NULLS FIRST", "NULLS LAST"])
                }
                Clause::Value if command(query.first()) == Command::Update && starts_expression => {
                    add(&["DEFAULT"]);
                }
                _ => {}
            }
        }
        Clause::AfterRelation => match command(query.first()) {
            Command::Update if !left.iter().any(|t| t.keyword("FROM")) => add(&["AS", "SET"]),
            Command::Delete => add(&["AS", "RETURNING", "USING", "WHERE"]),
            Command::Table => add(&["LIMIT", "OFFSET", "ORDER BY"]),
            _ => add(AFTER_SOURCE),
        },
        Clause::InsertTail => add(&["DEFAULT VALUES", "SELECT", "VALUES"]),
        Clause::Other if left.len() == 1 => match command(query.first()) {
            Command::Insert => add(&["INTO"]),
            Command::Delete => add(&["FROM"]),
            _ => {}
        },
        Clause::Other | Clause::Relation | Clause::Assignment | Clause::InsertColumns => {}
    }
}

/// Complete a UTF-8 identifier fragment using an immutable session catalog.
pub fn complete(
    sql: &str,
    caret: usize,
    standard_strings: bool,
    catalog: &Catalog,
) -> Vec<Suggestion> {
    if !sql.is_char_boundary(caret) {
        return Vec::new();
    }
    let lexed = lex(sql, caret, standard_strings);
    if lexed.suppressed || lexed.suppressed_boundary {
        return Vec::new();
    }
    let root_items = lexed.items(0);
    let root = statement(sql, &root_items, caret);
    let physical = lexed.group_at(caret);
    let local_items = lexed.items(physical);
    let local = if physical == 0 { root } else { &local_items };
    let fragment = Fragment::at(local, caret);
    let mut scopes = vec![physical];
    while let Some((parent, _)) = lexed.groups[*scopes.last().unwrap_or(&0)].parent {
        scopes.push(parent);
    }
    let query_scope = scopes
        .iter()
        .copied()
        .find(|&group| {
            if group == 0 {
                return true;
            }
            let items = lexed.items(group);
            keyword(
                items.first(),
                &[
                    "SELECT", "WITH", "TABLE", "VALUES", "UPDATE", "INSERT", "DELETE",
                ],
            )
        })
        .unwrap_or(0);
    let scope_items = lexed.items(query_scope);
    let scope = if query_scope == 0 { root } else { &scope_items };
    let ctes = ctes_in_scope(&lexed, &scopes, root, caret);
    let (_, command_start) = split_with(scope);
    if command_start > 0
        && scope
            .get(command_start - 1)
            .is_some_and(|token| caret < token.range.end)
    {
        return Vec::new();
    }
    let query = query_branch(&scope[command_start..], caret);
    let left = &query[..query.partition_point(|t| t.range.start < fragment.before)];
    let local_left = &local[..local.partition_point(|t| t.range.end <= fragment.before)];
    let mut clause = scan(left).clause;
    let full = scan(query);
    if full
        .insert_columns
        .is_some_and(|group| scopes.contains(&group))
    {
        clause = Clause::InsertColumns;
    }
    if keyword(left.last(), &["AS"]) || keyword(local_left.last(), &["AS"]) {
        return Vec::new();
    }
    let mut suggestions = Vec::new();
    add_keywords(&fragment, clause, query, left, local_left, &mut suggestions);
    match clause {
        Clause::Relation => add_relations(&fragment, catalog, &ctes, &mut suggestions),
        Clause::Projection
        | Clause::Predicate
        | Clause::Grouping
        | Clause::Ordering
        | Clause::Assignment
        | Clause::Value
        | Clause::Returning
        | Clause::InsertColumns
            if !keyword(local_left.last(), &["ORDER", "GROUP"]) =>
        {
            add_columns(
                &fragment,
                &full,
                clause,
                &lexed,
                catalog,
                &ctes,
                &mut suggestions,
            );
        }
        _ => {}
    }
    suggestions.sort_by(|a, b| {
        a.label
            .to_lowercase()
            .cmp(&b.label.to_lowercase())
            .then_with(|| a.label.cmp(&b.label))
            .then_with(|| a.replacement.cmp(&b.replacement))
    });
    suggestions.dedup();
    suggestions
}

#[cfg(test)]
mod tests {
    use super::*;

    fn catalog() -> Catalog {
        let relation = |schema: &str, name: &str, columns: &[&str]| Relation {
            schema: schema.into(),
            name: name.into(),
            columns: columns.iter().map(|column| (*column).into()).collect(),
        };
        Catalog {
            search_path: vec!["app".into(), "public".into()],
            relations: vec![
                relation("public", "accounts", &["shadowed"]),
                relation(
                    "app",
                    "accounts",
                    &["id", "account_name", "CaseName", "say\"hi", "select"],
                ),
                relation("public", "orders", &["id", "order_total"]),
                relation("private", "accounts", &["secret_code"]),
                relation("private", "daily totals", &["total"]),
            ],
        }
    }

    fn fixture(marked: &str) -> (String, usize) {
        let caret = marked.find('▏').unwrap();
        (marked.replacen('▏', "", 1), caret)
    }

    fn suggestions(marked: &str) -> Vec<Suggestion> {
        let (sql, caret) = fixture(marked);
        complete(&sql, caret, true, &catalog())
    }

    fn labels(marked: &str) -> Vec<String> {
        suggestions(marked).into_iter().map(|s| s.label).collect()
    }

    fn assert_labels(marked: &str, include: &[&str], exclude: &[&str]) {
        let actual = labels(marked);
        for label in include {
            assert!(
                actual.iter().any(|s| s == label),
                "{marked}: missing {label} in {actual:?}"
            );
        }
        for label in exclude {
            assert!(
                !actual.iter().any(|s| s == label),
                "{marked}: unexpected {label} in {actual:?}"
            );
        }
    }

    fn apply(marked: &str, label: &str) -> String {
        let (mut sql, caret) = fixture(marked);
        let choice = complete(&sql, caret, true, &catalog())
            .into_iter()
            .find(|s| s.label == label)
            .unwrap_or_else(|| panic!("no {label} suggestion for {marked}"));
        sql.replace_range(choice.range, &choice.replacement);
        sql
    }

    #[test]
    fn absent_resolved_and_unresolved_sources() {
        assert_labels(
            "SELECT ▏",
            &["ALL", "DISTINCT", "account_name", "order_total"],
            &["accounts", "orders", "shadowed", "secret_code", "WHERE"],
        );
        assert_labels(
            "SELECT ▏ FROM accounts",
            &["account_name", "DISTINCT"],
            &["order_total", "accounts", "shadowed", "secret_code"],
        );
        assert_labels(
            "SELECT ▏ FROM missing",
            &["DISTINCT"],
            &["account_name", "order_total"],
        );
        assert_labels(
            "SELECT ▏ FROM",
            &["DISTINCT", "account_name", "order_total"],
            &["accounts", "orders"],
        );
        assert_labels(
            "SELECT ▏ FROM missing.",
            &["DISTINCT"],
            &["account_name", "order_total"],
        );
        assert_labels(
            "SELECT * FROM accounts WHERE ▏",
            &["account_name", "NULL"],
            &["order_total", "DISTINCT", "accounts"],
        );
        assert_labels(
            "SELECT * FROM private.accounts WHERE ▏",
            &["secret_code"],
            &["account_name", "shadowed"],
        );
    }

    #[test]
    fn relation_positions_respect_path_and_schema() {
        assert_eq!(labels("SELECT * FROM ▏"), ["accounts", "orders"]);
        assert_eq!(
            labels("SELECT * FROM accounts JOIN ▏"),
            ["accounts", "orders"]
        );
        assert_eq!(labels("SELECT * FROM accounts, ▏"), ["accounts", "orders"]);
        assert_eq!(
            labels("SELECT * FROM private.▏"),
            ["accounts", "daily totals"]
        );
        assert_eq!(
            apply(
                "SELECT * FROM \"private\".\"da▏y\" WHERE true",
                "daily totals"
            ),
            "SELECT * FROM \"private\".\"daily totals\" WHERE true"
        );
        assert_eq!(labels("SELECT * FROM missing.▏"), Vec::<String>::new());
    }

    #[test]
    fn uses_left_prefix_and_sources_on_both_sides() {
        assert_eq!(
            apply(
                "SELECT a.ac▏count_name FROM accounts AS a JOIN orders o ON a.id = o.id",
                "account_name",
            ),
            "SELECT a.account_name FROM accounts AS a JOIN orders o ON a.id = o.id"
        );
        assert_labels(
            "SELECT a.▏ FROM accounts a JOIN orders o ON true",
            &["id", "account_name"],
            &["order_total", "DISTINCT"],
        );
        assert_labels(
            "SELECT ▏ FROM accounts a JOIN orders o ON true",
            &["id (a)", "id (o)", "account_name", "order_total"],
            &["id"],
        );
        assert_eq!(
            apply("SELECT i▏d FROM accounts a JOIN orders o ON true", "id (o)"),
            "SELECT o.id FROM accounts a JOIN orders o ON true"
        );
        assert_eq!(
            apply(
                "SELECT * FROM accounts a JOIN orders o ON a.ac▏typo = o.id",
                "account_name"
            ),
            "SELECT * FROM accounts a JOIN orders o ON a.account_nametypo = o.id"
        );
        assert_eq!(
            labels("SELECT unknown.▏ FROM accounts a JOIN orders o ON true"),
            Vec::<String>::new()
        );
        assert_eq!(
            apply(
                "SELECT ▏ FROM app.accounts JOIN public.accounts ON true",
                "account_name",
            ),
            "SELECT account_name FROM app.accounts JOIN public.accounts ON true"
        );
        assert_labels(
            "SELECT id IS DISTINCT FROM ▏",
            &["account_name", "order_total"],
            &["accounts"],
        );
    }

    #[test]
    fn preserves_an_adjacent_identifier_after_the_caret() {
        let catalog = Catalog {
            search_path: vec!["public".into()],
            relations: vec![Relation {
                schema: "public".into(),
                name: "employees".into(),
                columns: vec!["company_id".into(), "employee_id".into()],
            }],
        };
        for (marked, expected) in [
            (
                "SELECT comp▏employee_id FROM ",
                "SELECT company_idemployee_id FROM ",
            ),
            (
                "SELECT comp▏employee_id FROM employees",
                "SELECT company_idemployee_id FROM employees",
            ),
            (
                "SELECT e.comp▏employee_id FROM employees e",
                "SELECT e.company_idemployee_id FROM employees e",
            ),
            (
                "SELECT comp▏any_id, employee_id FROM employees",
                "SELECT company_id, employee_id FROM employees",
            ),
        ] {
            let (mut sql, caret) = fixture(marked);
            let suggestions = complete(&sql, caret, true, &catalog);
            assert_eq!(suggestions.len(), 1, "{marked}: {suggestions:?}");
            let choice = &suggestions[0];
            assert_eq!(choice.label, "company_id");
            if marked.contains("▏employee_id") {
                assert_eq!(choice.range.end, caret);
            }
            sql.replace_range(choice.range.clone(), &choice.replacement);
            assert_eq!(sql, expected);
        }
        let (sql, caret) = fixture("SELECT comp▏employee_id FROM missing");
        assert!(complete(&sql, caret, true, &catalog).is_empty());
    }

    #[test]
    fn honors_quoted_prefixes_and_postgresql_insertion() {
        assert_eq!(
            apply("SELECT CAS▏eName FROM accounts", "CaseName"),
            "SELECT \"CaseName\" FROM accounts"
        );
        assert_eq!(
            apply("SELECT \"Ca▏seWrong\" FROM accounts", "CaseName"),
            "SELECT \"CaseName\" FROM accounts"
        );
        assert!(labels("SELECT \"ca▏ FROM accounts").is_empty());
        assert!(labels("SELECT \"ca▏\" FROM accounts").is_empty());
        assert_eq!(
            apply("SELECT \"A\".sa▏ FROM accounts AS \"A\"", "say\"hi"),
            "SELECT \"A\".\"say\"\"hi\" FROM accounts AS \"A\""
        );
        assert_eq!(
            apply("SELECT se▏l FROM accounts", "select"),
            "SELECT \"select\"l FROM accounts"
        );
    }

    #[test]
    fn scopes_write_columns_separately_from_values() {
        assert_labels(
            "UPDATE accounts SET ▏ FROM orders",
            &["id", "account_name"],
            &["order_total", "NULL", "DISTINCT"],
        );
        assert_labels(
            "UPDATE accounts SET account_name = ▏ FROM orders",
            &["account_name", "order_total", "NULL", "DEFAULT"],
            &["DISTINCT"],
        );
        assert_labels(
            "UPDATE accounts SET id = 1, ▏ FROM orders",
            &["account_name"],
            &["order_total", "NULL"],
        );
        assert_labels(
            "INSERT INTO accounts (▏",
            &["id", "account_name"],
            &["order_total", "DISTINCT", "accounts"],
        );
        assert_eq!(
            apply(
                "INSERT INTO accounts (id, ac▏count_name) VALUES (1, 'a')",
                "account_name"
            ),
            "INSERT INTO accounts (id, account_name) VALUES (1, 'a')"
        );
        assert_labels(
            "DELETE FROM accounts WHERE ▏",
            &["account_name"],
            &["order_total"],
        );
        assert_labels("UPDATE missing SET ▏", &[], &["id", "account_name"]);
        assert!(labels("UPDATE accounts a SET a.▏").is_empty());
    }

    #[test]
    fn understands_nested_query_cte_and_derived_outputs() {
        assert_labels(
            "SELECT * FROM accounts WHERE EXISTS (SELECT ▏ FROM orders)",
            &["order_total", "DISTINCT"],
            &["account_name"],
        );
        assert_labels(
            "SELECT (lower(▏)) FROM accounts",
            &["account_name"],
            &["order_total", "DISTINCT"],
        );
        assert_labels(
            "SELECT ▏ FROM (SELECT id, 42 AS score, * FROM accounts) AS x",
            &["id", "score"],
            &["account_name", "order_total"],
        );
        assert_labels(
            "WITH a (x) AS (SELECT id FROM accounts) SELECT a.▏ FROM a",
            &["x"],
            &["id", "account_name", "order_total"],
        );
        assert_labels(
            "WITH a AS (SELECT 1 AS x), b AS (SELECT ▏ FROM a) SELECT * FROM b",
            &["x"],
            &["id", "account_name"],
        );
        assert_labels(
            "WITH accounts AS (SELECT * FROM orders) SELECT ▏ FROM accounts",
            &["DISTINCT"],
            &["account_name", "order_total"],
        );
        assert_labels(
            "SELECT id FROM accounts UNION ALL SELECT ▏ FROM orders",
            &["order_total"],
            &["account_name"],
        );
        assert_labels(
            "SELECT ▏ FROM (SELECT * FROM orders) x",
            &["DISTINCT"],
            &["id", "account_name", "order_total"],
        );
    }

    #[test]
    fn tolerates_unfinished_sql_and_keeps_neighbors_separate() {
        assert_labels(
            "SELECT ▏ FROM accounts; SELECT * FROM orders",
            &["account_name"],
            &["order_total"],
        );
        assert_labels(
            "SELECT * FROM orders; SELECT ▏ FROM accounts",
            &["account_name"],
            &["order_total"],
        );
        assert_labels(
            "SELECT ▏ FROM accounts\r\n \t\r\nSELECT * FROM orders",
            &["account_name"],
            &["order_total"],
        );
        assert_labels(
            "SELECT * FROM accounts\n\nWHERE ▏",
            &["account_name", "NULL"],
            &["order_total"],
        );
        assert_labels(
            "UPDATE accounts\n\nSET ▏",
            &["account_name"],
            &["order_total"],
        );
        assert_labels(
            "SELECT * FROM accounts ORDER B▏",
            &["BY"],
            &["BETWEEN", "account_name"],
        );
    }

    #[test]
    fn suppresses_strings_comments_and_invalid_utf8_offsets() {
        for marked in [
            "SELECT 'x'';▏x' FROM accounts",
            "SELECT E'x\\';▏x' FROM accounts",
            "SELECT E'▏",
            "SELECT U&'a▏'",
            "SELECT $$; ▏ $$ FROM accounts",
            "SELECT $tag$; $$ ▏ $tag$ FROM accounts",
            "SELECT $é$; ▏",
            "SELECT /* outer /* nested */ ; ▏ */ id FROM accounts",
            "SELECT id -- ▏\nFROM accounts",
        ] {
            assert!(labels(marked).is_empty(), "{marked}");
        }
        let (sql, caret) = fixture("SELECT 'x\\' ▏inside' FROM accounts");
        assert!(complete(&sql, caret, false, &catalog()).is_empty());
        assert!(!complete(&sql, caret, true, &catalog()).is_empty());
        assert!(complete("SELECT é", 8, true, &catalog()).is_empty());
        assert!(complete("SELECT é", 99, true, &catalog()).is_empty());
        assert_eq!(
            apply("SELECT 'é;', ac▏ FROM accounts", "account_name"),
            "SELECT 'é;', account_name FROM accounts"
        );
    }

    #[test]
    fn empty_catalog_still_completes_keywords() {
        let (sql, caret) = fixture("SELECT dis▏");
        let items = complete(&sql, caret, true, &Catalog::default());
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].replacement, "DISTINCT");
        assert_eq!(items[0].range, 7..10);
    }
}
