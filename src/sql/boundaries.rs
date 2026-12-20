use std::ops::Range;

use pg_query::{NodeEnum, ParserOptions};

const NO_STATEMENT: &str = "Place the cursor in a SQL statement.";
const SPLIT_CONTINUATION: &str = "A blank line splits a possible SQL continuation. Remove it or add a semicolon between commands.";
const STREAMING_COPY: &str = "Streaming COPY FROM STDIN and COPY TO STDOUT are not supported.";
const ONE_COMMAND: &str = "Select only one SQL command.";

#[derive(Debug)]
pub struct Analysis {
    regions: Vec<Region>,
    adjacent: Vec<Region>,
}

#[derive(Debug)]
struct Region {
    start: usize,
    last_caret: usize,
    target: Result<Range<usize>, String>,
}

impl Analysis {
    /// Resolve a UTF-8 byte caret for the document used to build this analysis.
    pub fn target(&self, caret: usize) -> Result<Range<usize>, String> {
        let next = self.regions.partition_point(|region| region.start <= caret);
        next.checked_sub(1)
            .and_then(|index| self.regions.get(index))
            .filter(|region| caret <= region.last_caret)
            .or_else(|| {
                let next = self
                    .adjacent
                    .partition_point(|region| region.start <= caret);
                self.adjacent
                    .get(next.checked_sub(1)?)
                    .filter(|region| caret <= region.last_caret)
            })
            .map_or_else(
                || Err(NO_STATEMENT.to_string()),
                |region| region.target.clone(),
            )
    }
}

/// Analyze once per document revision and session string setting.
pub fn analyze(sql: &str, standard_strings: bool) -> Analysis {
    let (tokens, _) = lex(sql, standard_strings);
    let mut regions = Vec::new();
    let mut start = 0;
    let mut last_terminator = None;
    let mut idx = 0;
    while let Some(token) = tokens.get(idx) {
        idx += 1;
        if token.kind != Kind::Terminator {
            continue;
        }

        while let Some(comment) = tokens.get(idx) {
            let prev_end = tokens[idx - 1].range.end;
            if comment.kind.is_comment()
                && comment.closed
                && !has_newline(&sql[prev_end..comment.range.start])
            {
                idx += 1;
            } else {
                break;
            }
        }

        let end = tokens[idx - 1].range.end;
        if tokens[start..idx].iter().any(Token::is_sql) {
            resolve(sql, &tokens[start..idx], standard_strings, &mut regions);
            last_terminator = Some((regions.len() - 1, end));
        } else if let Some((previous, previous_end)) = last_terminator.take()
            && !has_newline(&sql[previous_end..token.range.start])
        {
            // Empty semicolons are not executable; an inline comment still belongs
            // to the preceding command if the semicolons are on its line.
            if tokens[idx - 1].kind.is_comment() {
                let region: &mut Region = &mut regions[previous];
                if let Ok(range) = &mut region.target {
                    range.end = end;
                    region.last_caret = end;
                }
            }
            last_terminator = Some((previous, end));
        }
        start = idx;
    }
    resolve(sql, &tokens[start..], standard_strings, &mut regions);
    let mut end_of_line = 0;
    for region in &mut regions {
        if region.last_caret > end_of_line {
            end_of_line = line_end(sql, region.last_caret);
        }
        region.last_caret = end_of_line;
    }
    let adjacent = adjacent_blank_lines(sql, &regions);
    Analysis { regions, adjacent }
}

fn adjacent_blank_lines(sql: &str, regions: &[Region]) -> Vec<Region> {
    let mut candidates = std::collections::BTreeMap::new();
    for (index, region) in regions.iter().enumerate() {
        let line = sql[..region.start].rfind(['\r', '\n']);
        let before = line
            .map(|end| {
                let end = if sql[..=end].ends_with("\r\n") {
                    end - 1
                } else {
                    end
                };
                let start = sql[..end].rfind(['\r', '\n']).map_or(0, |i| i + 1);
                (start, end)
            })
            .filter(|(start, _)| index == 0 || regions[index - 1].last_caret < *start);
        let after = sql[region.last_caret..]
            .chars()
            .next()
            .map(|ch| {
                let separator = if ch == '\r' && sql[region.last_caret..].starts_with("\r\n") {
                    2
                } else {
                    1
                };
                let start = region.last_caret + separator;
                (start, line_end(sql, start))
            })
            .filter(|(_, end)| regions.get(index + 1).is_none_or(|next| *end < next.start));
        for (start, end) in before.into_iter().chain(after) {
            if sql[start..end].bytes().all(|b| matches!(b, b' ' | b'\t')) {
                candidates
                    .entry(start)
                    .and_modify(|candidate| *candidate = None)
                    .or_insert_with(|| {
                        Some(Region {
                            start,
                            last_caret: end,
                            target: region.target.clone(),
                        })
                    });
            }
        }
    }
    candidates.into_values().flatten().collect()
}

/// Validate exactly the selection. Reversed selections refer to the same byte slice.
pub fn selection(
    sql: &str,
    range: Range<usize>,
    standard_strings: bool,
) -> Result<Range<usize>, String> {
    let range = range.start.min(range.end)..range.start.max(range.end);
    let text = sql
        .get(range.clone())
        .ok_or_else(|| "Selection does not match the SQL buffer.".to_string())?;
    let (tokens, _) = lex(text, standard_strings);
    if let Some(token) = tokens.iter().find(|token| !token.closed) {
        return Err(unclosed_message(sql, token, range.start));
    }
    if blocks(text, &tokens)
        .filter(|block| block.iter().any(Token::is_sql))
        .nth(1)
        .is_some()
    {
        return Err(ONE_COMMAND.to_string());
    }
    match parse_one(text, standard_strings)? {
        Command::Runnable => Ok(range),
        Command::StreamingCopy => Err(STREAMING_COPY.to_string()),
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Command {
    Runnable,
    StreamingCopy,
}

fn parse_one(sql: &str, standard_strings: bool) -> Result<Command, String> {
    let options = if standard_strings {
        ParserOptions::DEFAULT
    } else {
        ParserOptions::DISABLE_STANDARD_CONFORMING_STRINGS
    };
    let parsed = pg_query::parse(sql, options).map_err(|error| format!("Invalid SQL: {error}"))?;
    let raw = match parsed.protobuf.stmts.as_slice() {
        [raw] => raw,
        [] => return Err(NO_STATEMENT.to_string()),
        _ => return Err(ONE_COMMAND.to_string()),
    };
    match raw.stmt.as_ref().and_then(|node| node.node.as_ref()) {
        Some(NodeEnum::CopyStmt(copy)) if copy.filename.is_empty() && !copy.is_program => {
            Ok(Command::StreamingCopy)
        }
        Some(_) => Ok(Command::Runnable),
        None => Err(NO_STATEMENT.to_string()),
    }
}

fn resolve(sql: &str, tokens: &[Token], standard_strings: bool, out: &mut Vec<Region>) {
    let mut previous = None::<(usize, bool, bool)>;
    for block in blocks(sql, tokens) {
        let unclosed = block.iter().find(|token| !token.closed);
        let Some(range) =
            source_span(sql, block).or_else(|| unclosed.map(|token| token.range.clone()))
        else {
            continue;
        };
        let parsed = match unclosed {
            Some(token) => Err(unclosed_message(sql, token, 0)),
            None => parse_one(&sql[range.clone()], standard_strings),
        };
        let valid = parsed.is_ok();
        let starts_command = block
            .iter()
            .find(|token| token.is_sql())
            .is_none_or(|first| starts_command(sql, first));
        let mut current = region(range, parsed);
        if let Some((index, previous_valid, previous_starts_command)) = previous {
            let left = &mut out[index];
            // A detached clause must not turn a filtered command into a broader one.
            if (!starts_command && !valid)
                || (!previous_valid && !previous_starts_command)
                || ((!previous_valid || !starts_command)
                    && valid
                    && parse_one(&sql[left.start..current.last_caret], standard_strings).is_ok())
            {
                left.target = Err(SPLIT_CONTINUATION.to_string());
                if unclosed.is_none() {
                    current.target = Err(SPLIT_CONTINUATION.to_string());
                }
            }
        }
        previous = Some((out.len(), valid, starts_command));
        out.push(current);
    }
}

fn starts_command(sql: &str, token: &Token) -> bool {
    // FETCH and WITH can also open a trailing clause.
    token.kind == Kind::Word
        && [
            "ABORT",
            "ALTER",
            "ANALYZE",
            "BEGIN",
            "CALL",
            "CHECKPOINT",
            "CLOSE",
            "CLUSTER",
            "COMMENT",
            "COMMIT",
            "COPY",
            "CREATE",
            "DEALLOCATE",
            "DECLARE",
            "DELETE",
            "DISCARD",
            "DO",
            "DROP",
            "END",
            "EXECUTE",
            "EXPLAIN",
            "GRANT",
            "IMPORT",
            "INSERT",
            "LISTEN",
            "LOAD",
            "LOCK",
            "MERGE",
            "MOVE",
            "NOTIFY",
            "PREPARE",
            "REASSIGN",
            "REFRESH",
            "REINDEX",
            "RELEASE",
            "RESET",
            "REVOKE",
            "ROLLBACK",
            "SAVEPOINT",
            "SECURITY",
            "SELECT",
            "SET",
            "SHOW",
            "START",
            "TABLE",
            "TRUNCATE",
            "UNLISTEN",
            "UPDATE",
            "VACUUM",
            "VALUES",
        ]
        .iter()
        .any(|word| sql[token.range.clone()].eq_ignore_ascii_case(word))
}

fn region(range: Range<usize>, command: Result<Command, String>) -> Region {
    Region {
        start: range.start,
        last_caret: range.end,
        target: command.and_then(|command| match command {
            Command::Runnable => Ok(range),
            Command::StreamingCopy => Err(STREAMING_COPY.to_string()),
        }),
    }
}

fn source_span(sql: &str, tokens: &[Token]) -> Option<Range<usize>> {
    let first = tokens.iter().position(Token::is_sql)?;
    let last = tokens
        .iter()
        .rposition(|token| token.is_sql() || token.kind == Kind::Terminator)?;
    let mut from = first;
    while from > 0 && !blank_gap(sql, &tokens[from - 1], &tokens[from]) {
        from -= 1;
    }
    let mut to = last;
    while to + 1 < tokens.len() && !blank_gap(sql, &tokens[to], &tokens[to + 1]) {
        to += 1;
    }
    let start = tokens[from].range.start;
    let before = sql.as_bytes()[..start]
        .iter()
        .rposition(|b| !matches!(b, b' ' | b'\t'));
    let start = match before {
        None => 0,
        Some(i) if matches!(sql.as_bytes()[i], b'\r' | b'\n') => i + 1,
        Some(_) => start,
    };
    Some(start..tokens[to].range.end)
}

fn line_end(sql: &str, start: usize) -> usize {
    sql[start..]
        .find(['\r', '\n'])
        .map_or(sql.len(), |i| start + i)
}

fn has_newline(text: &str) -> bool {
    text.contains(['\r', '\n'])
}

fn blank_gap(sql: &str, left: &Token, right: &Token) -> bool {
    blank_line_start(&sql[left.range.end..right.range.start]).is_some()
}

fn blank_line_start(gap: &str) -> Option<usize> {
    let newline = gap.find(['\r', '\n'])?;
    let rest = &gap[newline..];
    let width = if rest.starts_with("\r\n") { 2 } else { 1 };
    matches!(
        rest.as_bytes()[width..]
            .iter()
            .find(|b| !matches!(b, b' ' | b'\t')),
        Some(b'\r' | b'\n')
    )
    .then_some(newline + width)
}

fn blocks<'a>(sql: &'a str, tokens: &'a [Token]) -> impl Iterator<Item = &'a [Token]> {
    let mut start = 0;
    (1..=tokens.len()).filter_map(move |end| {
        if end == tokens.len()
            || (tokens[end].depth == 0 && blank_gap(sql, &tokens[end - 1], &tokens[end]))
        {
            let block = &tokens[start..end];
            start = end;
            Some(block)
        } else {
            None
        }
    })
}

pub(super) fn completion_span(sql: &str, caret: usize, standard_strings: bool) -> Range<usize> {
    let (tokens, depth) = lex(sql, standard_strings);
    let mut start = 0;
    let mut previous_end = 0;
    for token in &tokens {
        if token.depth == 0
            && let Some(offset) = blank_line_start(&sql[previous_end..token.range.start])
        {
            let boundary = previous_end + offset;
            if caret < boundary {
                return start..boundary;
            }
            start = boundary;
        }
        if token.kind == Kind::Terminator {
            if caret <= token.range.start {
                return start..token.range.start;
            }
            start = token.range.end;
        }
        previous_end = token.range.end;
    }
    if depth == 0
        && let Some(offset) = blank_line_start(&sql[previous_end..])
    {
        let boundary = previous_end + offset;
        if caret < boundary {
            return start..boundary;
        }
        start = boundary;
    }
    start..sql.len()
}

fn unclosed_message(sql: &str, token: &Token, offset: usize) -> String {
    let before = &sql[..offset + token.range.start];
    let mut line = 1;
    let mut col = 1;
    let mut after_cr = false;
    for ch in before.chars() {
        match ch {
            '\r' => {
                line += 1;
                col = 1;
            }
            '\n' if after_cr => {}
            '\n' => {
                line += 1;
                col = 1;
            }
            _ => col += 1,
        }
        after_cr = ch == '\r';
    }
    let kind = match token.kind {
        Kind::BlockComment => "block comment",
        Kind::QuotedIdentifier => "quoted identifier",
        Kind::DollarString => "dollar-quoted string",
        _ => "string literal",
    };
    format!("Unclosed {kind} at line {line}, column {col}.")
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Kind {
    Word,
    QuotedIdentifier,
    String,
    DollarString,
    LineComment,
    BlockComment,
    Terminator,
    Other,
}

impl Kind {
    fn is_comment(self) -> bool {
        matches!(self, Self::LineComment | Self::BlockComment)
    }
}

#[derive(Debug)]
struct Token {
    range: Range<usize>,
    kind: Kind,
    closed: bool,
    depth: usize,
}

impl Token {
    fn is_sql(&self) -> bool {
        !self.kind.is_comment() && self.kind != Kind::Terminator
    }
}

fn lex(sql: &str, standard_strings: bool) -> (Vec<Token>, usize) {
    let b = sql.as_bytes();
    let mut tokens = Vec::<Token>::new();
    let mut i = 0;
    let mut parens = 0_usize;
    let mut atomic = Vec::<usize>::new();
    let mut preceding_begin = false;
    let mut command_prefix = Vec::new();
    let mut create_rule = false;
    let mut create_routine = false;

    while let Some(&next) = b.get(i) {
        if next.is_ascii_whitespace() || next == b'\x0b' {
            i += 1;
            continue;
        }
        let start = i;
        let depth = parens + atomic.len();
        if depth == 0
            && let Some(previous) = tokens.last()
            && blank_line_start(&sql[previous.range.end..start]).is_some()
        {
            preceding_begin = false;
            command_prefix.clear();
            create_rule = false;
            create_routine = false;
        }
        let (kind, closed) = match &b[i..] {
            [b'-', b'-', ..] => {
                i = line_end(sql, i);
                (Kind::LineComment, true)
            }
            [b'/', b'*', ..] => {
                let mut nesting = 1;
                i += 2;
                while i < b.len() && nesting > 0 {
                    match &b[i..] {
                        [b'/', b'*', ..] => {
                            nesting += 1;
                            i += 2;
                        }
                        [b'*', b'/', ..] => {
                            nesting -= 1;
                            i += 2;
                        }
                        _ => i += 1,
                    }
                }
                (Kind::BlockComment, nesting == 0)
            }
            [b'E' | b'e', b'\'', ..] => {
                let closed;
                (i, closed) = quoted(sql, i + 1, b'\'', true);
                (Kind::String, closed)
            }
            [b'B' | b'b' | b'X' | b'x', b'\'', ..] | [b'U' | b'u', b'&', b'\'', ..] => {
                let closed;
                let quote = i + if matches!(next, b'U' | b'u') { 2 } else { 1 };
                (i, closed) = quoted(sql, quote, b'\'', false);
                (Kind::String, closed)
            }
            [b'U' | b'u', b'&', b'"', ..] | [b'"', ..] => {
                let closed;
                (i, closed) = quoted(sql, i + if next == b'"' { 0 } else { 2 }, b'"', false);
                (Kind::QuotedIdentifier, closed)
            }
            [b'\'', ..] => {
                let closed;
                (i, closed) = quoted(sql, i, b'\'', !standard_strings);
                (Kind::String, closed)
            }
            [b'$', ..] if dollar_tag(b, i).is_some() => {
                let tag_end = dollar_tag(b, i).unwrap_or(i + 1);
                let end = sql[tag_end..].find(&sql[i..tag_end]);
                i = end.map_or(b.len(), |pos| pos + tag_end + (tag_end - i));
                (Kind::DollarString, end.is_some())
            }
            [b';', ..] if atomic.is_empty() && !(create_rule && parens > 0) => {
                i += 1;
                parens = 0;
                create_rule = false;
                create_routine = false;
                command_prefix.clear();
                (Kind::Terminator, true)
            }
            _ if identifier_start(next) => {
                i += 1;
                while b
                    .get(i)
                    .is_some_and(|&ch| identifier_start(ch) || ch.is_ascii_digit() || ch == b'$')
                {
                    i += 1;
                }
                let word = &sql[start..i];
                if word.eq_ignore_ascii_case("atomic") && preceding_begin && create_routine {
                    atomic.push(0);
                } else if let Some(cases) = atomic.last_mut() {
                    if word.eq_ignore_ascii_case("case") {
                        *cases += 1;
                    } else if word.eq_ignore_ascii_case("end") {
                        if *cases == 0 {
                            atomic.pop();
                        } else {
                            *cases -= 1;
                        }
                    }
                }
                (Kind::Word, true)
            }
            _ => {
                if next == b'(' {
                    parens += 1;
                } else if next == b')' {
                    parens = parens.saturating_sub(1);
                }
                i += 1;
                (Kind::Other, true)
            }
        };
        if !kind.is_comment() {
            preceding_begin = kind == Kind::Word && sql[start..i].eq_ignore_ascii_case("begin");
            if depth == 0 && kind == Kind::Word && sql[start..i].eq_ignore_ascii_case("create") {
                command_prefix.clear();
                command_prefix.push(&sql[start..i]);
            } else if kind != Kind::Terminator
                && !command_prefix.is_empty()
                && command_prefix.len() < 4
            {
                command_prefix.push(&sql[start..i]);
                let keyword = |idx: usize, word| {
                    command_prefix
                        .get(idx)
                        .is_some_and(|value| value.eq_ignore_ascii_case(word))
                };
                let command = if keyword(1, "or") && keyword(2, "replace") {
                    3
                } else {
                    1
                };
                create_rule |= keyword(command, "rule");
                create_routine |= keyword(command, "function") || keyword(command, "procedure");
            }
        }
        tokens.push(Token {
            range: start..i,
            kind,
            closed,
            depth,
        });
    }
    (tokens, parens + atomic.len())
}

fn identifier_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_' || b >= 0x80
}

fn dollar_tag(bytes: &[u8], start: usize) -> Option<usize> {
    let mut pos = start + 1;
    match bytes.get(pos).copied()? {
        b'$' => return Some(pos + 1),
        ch if identifier_start(ch) => pos += 1,
        _ => return None,
    }
    while bytes
        .get(pos)
        .is_some_and(|&ch| identifier_start(ch) || ch.is_ascii_digit())
    {
        pos += 1;
    }
    (bytes.get(pos) == Some(&b'$')).then_some(pos + 1)
}

fn quoted(sql: &str, start: usize, quote: u8, escapes: bool) -> (usize, bool) {
    let b = sql.as_bytes();
    let mut i = start + 1;
    while let Some(&ch) = b.get(i) {
        if escapes && ch == b'\\' {
            i = (i + 2).min(b.len());
        } else if ch == quote {
            i += 1;
            if b.get(i) == Some(&quote) {
                i += 1;
            } else if let Some(next) = (quote == b'\'')
                .then(|| quote_continuation(sql, i))
                .flatten()
            {
                i = next;
            } else {
                return (i, true);
            }
        } else {
            i += 1;
        }
    }
    (b.len(), false)
}

fn quote_continuation(sql: &str, mut i: usize) -> Option<usize> {
    let b = sql.as_bytes();
    let mut newline = false;
    loop {
        match b.get(i..)? {
            [b'\r' | b'\n', ..] => {
                newline = true;
                i += 1;
            }
            [b' ' | b'\t' | b'\x0b' | b'\x0c', ..] => i += 1,
            [b'-', b'-', ..] => i = line_end(sql, i),
            [b'\'', ..] if newline => return Some(i + 1),
            _ => return None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn span(sql: &str, text: &str) -> Range<usize> {
        let start = sql.find(text).expect("fixture contains expected text");
        start..start + text.len()
    }

    #[test]
    fn spec_example_targets_exactly_four_statements() {
        let first = "-- Recent requests\nSELECT id, 'a;b' AS label\nFROM requests\nORDER BY id DESC\nLIMIT 10";
        let update = "UPDATE requests\nSET status = 'approved'\n-- Keep the filter.\nWHERE id = 42\nRETURNING id, status;";
        let sql = format!("{first}\n\n{update}\n\nSELECT 1; SELECT 2; -- second result");
        let analysis = analyze(&sql, true);
        assert_eq!(analysis.regions.len(), 4);
        for (marker, expected) in [
            ("-- Recent", first),
            ("LIMIT", first),
            ("SET status", update),
            ("WHERE", update),
            ("SELECT 1;", "SELECT 1;"),
            ("SELECT 2;", "SELECT 2; -- second result"),
            ("-- second", "SELECT 2; -- second result"),
        ] {
            assert_eq!(
                analysis.target(span(&sql, marker).start),
                Ok(span(&sql, expected))
            );
        }
        assert_eq!(
            analysis.target(first.len() + 1),
            Err(NO_STATEMENT.to_string())
        );
    }

    #[test]
    fn separators_indentation_and_isolated_comments() {
        let sql = "-- orphan\r\n \t\r\n  SELECT 'é';;  SELECT 2; \r\n\r\n-- orphan after";
        let analysis = analyze(sql, true);
        let first = span(sql, "  SELECT 'é';");
        let second = span(sql, "SELECT 2;");
        assert_eq!(analysis.target(first.start), Ok(first.clone()));
        assert_eq!(analysis.target(first.end - 1), Ok(first.clone()));
        assert_eq!(analysis.target(second.start - 1), Ok(first.clone()));
        assert_eq!(analysis.target(second.start), Ok(second.clone()));
        assert_eq!(analysis.target(second.end), Ok(second));
        assert_eq!(analysis.target(span(sql, " \t\r").start), Ok(first));
        for marker in ["-- orphan\r", "-- orphan after"] {
            assert_eq!(
                analysis.target(span(sql, marker).start),
                Err(NO_STATEMENT.to_string())
            );
        }
        let sql = "SELECT 1;; -- attached";
        assert_eq!(analyze(sql, true).target(sql.len()), Ok(0..sql.len()));
    }

    #[test]
    fn blank_lines_target_only_one_adjacent_statement() {
        let sql = "SELECT 1;\r\n \r\n\r\n\t\r\nSELECT 2;\r\n";
        let analysis = analyze(sql, true);
        assert_eq!(analysis.target(11), Ok(span(sql, "SELECT 1;")));
        assert_eq!(analysis.target(14), Err(NO_STATEMENT.to_string()));
        assert_eq!(analysis.target(16), Ok(span(sql, "SELECT 2;")));
        assert_eq!(analysis.target(sql.len()), Ok(span(sql, "SELECT 2;")));

        let sql = "SELECT 1;\n\nSELECT 2;";
        assert_eq!(analyze(sql, true).target(10), Err(NO_STATEMENT.to_string()));
    }

    #[test]
    fn blank_lines_split_top_level_sql_without_detaching_continuations() {
        let sql = "SELECT (\r\n \t\r\n  42\r\n)\r\n\r\nSELECT 2;\nUPDATE t SET v=1\n\nWHERE";
        let analysis = analyze(sql, true);
        assert_eq!(
            analysis.target(0),
            Ok(span(sql, "SELECT (\r\n \t\r\n  42\r\n)"))
        );
        let select = span(sql, "SELECT 2;");
        assert_eq!(analysis.target(select.start), Ok(select));
        for sql in [
            "UPDATE t SET v=1\n\nWHERE",
            "UPDATE t SET v=1\n\n-- The filter\nWHERE id=2;",
            "DELETE FROM t\n\n-- Isolated comment\n\nWHERE id=2",
            "WITH ids AS (SELECT 2)\n\nDELETE FROM t WHERE id IN (SELECT * FROM ids)",
            "INSERT INTO t\n\nSELECT 1",
            "CREATE TABLE t AS SELECT 1\n\nWITH NO DATA",
        ] {
            let analysis = analyze(sql, true);
            assert_eq!(
                analysis.target(0),
                Err(SPLIT_CONTINUATION.to_string()),
                "{sql}"
            );
            assert_eq!(
                analysis.target(sql.len()),
                Err(SPLIT_CONTINUATION.to_string()),
                "{sql}"
            );
            assert!(selection(sql, 0..sql.len(), true).is_err(), "{sql}");
        }
        let comment = "SELECT 1\n\n-- orphan\n\nSELECT 2";
        assert_eq!(analyze(comment, true).target(0), Ok(0..8));
        assert!(
            analyze(comment, true)
                .target(span(comment, "-- orphan").start)
                .is_err()
        );
    }

    #[test]
    fn blank_line_regions_are_independent_of_unfinished_commands() {
        let first = "SELECT 'é' -- first";
        let second = "-- next\r\nSELECT 2";
        let sql = format!("{first}\r\n \t\r\n{second}\r\n\r\nSELECT 'unfinished");
        let analysis = analyze(&sql, true);
        assert_eq!(analysis.target(0), Ok(span(&sql, first)));
        assert_eq!(
            analysis.target(span(&sql, "-- next").start),
            Ok(span(&sql, second))
        );
        assert_eq!(
            analysis.target(first.len() + 2),
            Err(NO_STATEMENT.to_string())
        );
        assert!(
            analysis
                .target(sql.len())
                .unwrap_err()
                .starts_with("Unclosed string literal")
        );

        let sql = "SELECT 1\n\nSELECT * FROM";
        assert_eq!(analyze(sql, true).target(0), Ok(0..8));
        assert!(analyze(sql, true).target(sql.len()).is_err());
    }

    #[test]
    fn preserves_quoted_commented_and_internal_separators() {
        let sql = "SELECT 'a'';b', E'a\\';b', \"c\"\";d\", /* outer ; /* inner ; */ */ $é$one;\n\ntwo;$é$; SELECT 2";
        let split = span(sql, "SELECT 2").start;
        let analysis = analyze(sql, true);
        assert_eq!(analysis.target(span(sql, "two;").start), Ok(0..split - 1));
        assert_eq!(analysis.target(sql.len()), Ok(split..sql.len()));
        let routine = "CREATE PROCEDURE p() LANGUAGE SQL BEGIN ATOMIC SELECT CASE WHEN true THEN 1 ELSE 2 END; SELECT 3; END;";
        let rule = "CREATE RULE r AS ON INSERT TO t DO ALSO (SELECT 1; SELECT 2);";
        let sql = format!("SELECT 0\n\n{routine} {rule}");
        let analysis = analyze(&sql, true);
        assert_eq!(
            analysis.target(span(&sql, "SELECT 3;").start),
            Ok(span(&sql, routine))
        );
        assert_eq!(
            analysis.target(span(&sql, "SELECT 2);").start),
            Ok(span(&sql, rule))
        );
    }

    #[test]
    fn legacy_backslash_strings_use_the_same_setting_for_lexing_and_parsing() {
        let sql = r"SELECT 'a\';b'; SELECT 2";
        let first = span(sql, r"SELECT 'a\';b';");
        assert_eq!(analyze(sql, false).target(0), Ok(first.clone()));
        assert_eq!(selection(sql, first.clone(), false), Ok(first.clone()));
        assert!(selection(sql, first, true).is_err());
        let continued = "SELECT E'a'\n'b\\';c';";
        assert_eq!(analyze(continued, true).target(0), Ok(0..continued.len()));
    }

    #[test]
    fn valid_semicolon_regions_survive_invalid_regions() {
        let sql = "SELECT 1; SELECT (; SELECT 2;\r\nSELECT é, 'unfinished;";
        let analysis = analyze(sql, true);
        assert_eq!(analysis.target(0), Ok(0..9));
        assert!(analysis.target(span(sql, "SELECT (").start).is_err());
        let valid = span(sql, "SELECT 2;");
        assert_eq!(analysis.target(valid.start), Ok(valid));
        assert_eq!(
            analysis.target(sql.len()),
            Err("Unclosed string literal at line 2, column 11.".to_string())
        );
        let sql = "SELECT 1; /* unclosed";
        assert_eq!(analyze(sql, true).target(0), Ok(0..9));
        assert!(analyze(sql, true).target(sql.len()).is_err());
    }

    #[test]
    fn exact_selection_validates_once_and_never_expands() {
        let sql = "SELECT 0; \n \tSELECT 'é'; -- exact \nSELECT 2;";
        let selected = span(sql, " \n \tSELECT 'é'; -- exact ");
        assert_eq!(selection(sql, selected.clone(), true), Ok(selected.clone()));
        let (end, start) = (selected.end, selected.start);
        assert_eq!(selection(sql, end..start, true), Ok(selected));
        assert!(selection(sql, 0..sql.len(), true).is_err());
        assert!(selection(sql, span(sql, "-- exact "), true).is_err());
        assert!(selection(sql, span(sql, "'é"), true).is_err());
        let unicode = span(sql, "é");
        assert!(selection(sql, unicode.start + 1..unicode.end, true).is_err());
    }

    #[test]
    fn streaming_copy_never_produces_a_runnable_range() {
        for sql in [
            "COPY t FROM STDIN;",
            "COPY t TO STDOUT;",
            "COPY (SELECT 1) TO STDOUT;",
        ] {
            assert_eq!(
                selection(sql, 0..sql.len(), true),
                Err(STREAMING_COPY.to_string())
            );
            assert_eq!(
                analyze(sql, true).target(0),
                Err(STREAMING_COPY.to_string())
            );
        }
        let sql = "COPY t FROM '/var/tmp/example.csv';";
        assert_eq!(selection(sql, 0..sql.len(), true), Ok(0..sql.len()));
        let sql = "COPY t TO STDOUT\n\nSELECT 1";
        let select = span(sql, "SELECT 1");
        assert_eq!(analyze(sql, true).target(select.start), Ok(select));
    }

    #[test]
    fn targets_many_blank_line_separated_commands() {
        let sql = ["SELECT 1"; 100].join("\n\n");
        let analysis = analyze(&sql, true);
        assert_eq!(analysis.regions.len(), 100);
        assert_eq!(analysis.target(0), Ok(0..8));
        assert_eq!(analysis.target(sql.len()), Ok(sql.len() - 8..sql.len()));
    }
}
