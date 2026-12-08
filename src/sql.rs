//! A small, conservative reader for the SQL that query guards see, in each supported dialect.
//!
//! The guards see the statement's text but not its bound values. These helpers lex the text
//! (skipping comments, string literals and quoted bodies), find the tables a statement names, and
//! normalise it. They only need to recognise what the query builder and ordinary hand-written SQL
//! produce. Anything they can't read must be treated as unknown by the caller, never as safe.
//!
//! The dialect is the connection's driver, which every query hook is told:
//!
//! | | PostgreSQL | MySQL | SQLite |
//! |---|---|---|---|
//! | `--` comment | always | only before whitespace, a control character or the end | always |
//! | `#` comment | no (an operator) | yes | no |
//! | `/* */` | nests | doesn't nest; `/*! … */` and `/*M! … */` run their content | doesn't nest |
//! | `"…"` | identifier | string, or identifier under `ANSI_QUOTES` | identifier, or string as a fallback |
//! | `` `…` `` | not quoting | identifier | identifier |
//! | `[…]` | not quoting | not quoting | identifier |
//! | backslash in `'…'` | only in `E'…'` | escapes, unless `NO_BACKSLASH_ESCAPES` | never |
//! | `$` | `$1` parameter, `$$`/`$tag$` quoting | an identifier character | `$name` parameter |
//!
//! Where a dialect is ambiguous (MySQL's `sql_mode`), the reader takes every reading: tables are
//! collected under each, and the statement is flagged [opaque](has_opaque_string) so the write
//! guard refuses it.

use laravel::db::Driver;

/// The SQL dialect a statement is read in.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum Dialect {
    /// PostgreSQL.
    #[default]
    Postgres,
    /// MySQL (and MariaDB, which the package refuses at boot).
    MySql,
    /// SQLite.
    Sqlite,
}

impl Dialect {
    /// The dialect of a connection's driver.
    pub(crate) const fn of(driver: Driver) -> Self {
        match driver {
            Driver::Postgres => Self::Postgres,
            Driver::MySql | Driver::MariaDb => Self::MySql,
            Driver::Sqlite => Self::Sqlite,
        }
    }
}

/// One lexical token of a statement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Token {
    /// A bare word, in lower case: a keyword or an unquoted identifier.
    Word(String),
    /// A quoted identifier, unquoted, in its original case. On MySQL a `"…"` token is read as one
    /// too, since `ANSI_QUOTES` makes it an identifier. On MySQL a byte outside ASCII in one makes
    /// the statement [unreadable](has_unreadable): MySQL folds such names in ways the guards
    /// don't.
    Quoted(String),
    /// A number, parameter or dollar-quoted body. Its content is never read.
    Literal,
    /// A `'…'` string (or PostgreSQL's `E'…'`), with its raw content between the quotes.
    Str(String),
    /// Any other character, such as `,`, `(`, `)`, `.`, `*` or `;`.
    Punct(char),
}

/// The tokens of `sql`, without whitespace or comments. An unterminated string, identifier or
/// comment swallows the rest of the statement, which the database would reject anyway.
pub(crate) fn tokens(sql: &str, dialect: Dialect) -> Vec<Token> {
    Lexer::new(sql, dialect).collect()
}

#[cfg(test)]
/// `sql` with every comment replaced by a space, and strings and identifiers left as they are.
/// The markers of a MySQL executable comment are removed but its content is kept, since MySQL
/// runs it.
pub(crate) fn strip_comments(sql: &str, dialect: Dialect) -> String {
    let mut lexer = Lexer::new(sql, dialect);
    let mut stripped = String::with_capacity(sql.len());
    let mut copied = 0;
    while let Some(next) = lexer.next_span() {
        if let Span::Comment(start, end) = next {
            stripped.push_str(&sql[copied..start]);
            stripped.push(' ');
            copied = end;
        }
    }
    stripped.push_str(&sql[copied..]);
    stripped
}

/// Whether `sql` has something the guards' text matching can't read reliably: a PostgreSQL
/// dollar-quoted body (`$$ … $$`, `$tag$ … $tag$`) or escape string (`E'…'`); or on MySQL a
/// `"…"` token (a string or an identifier, depending on `ANSI_QUOTES`), a backslash in a quoted
/// token (an escape, unless `NO_BACKSLASH_ESCAPES`), or an executable comment (`/*! … */`, run
/// or ignored depending on the server version).
pub(crate) fn has_opaque_string(sql: &str, dialect: Dialect) -> bool {
    let mut lexer = Lexer::new(sql, dialect);
    while lexer.next_span().is_some() {}
    lexer.opaque || has_unreadable(sql, dialect)
}

/// Whether `sql` has something the lexer can't classify, so no reading of it can be trusted:
/// a control character other than tab, line feed and carriage return (vertical tab and form feed
/// included, which the databases don't agree on), DEL, a byte outside ASCII outside quotes, a
/// PostgreSQL `U&` string or identifier, a brace (MySQL's ODBC escapes), a number run into a
/// word (`0or`, which old PostgreSQL versions split), or on SQLite a `'…'` string where an
/// identifier belongs (SQLite reads it as one), or a NUL byte anywhere, inside comments and
/// strings too. Implies [`has_opaque_string`].
pub(crate) fn has_unreadable(sql: &str, dialect: Dialect) -> bool {
    // A NUL anywhere, comments and strings included: SQLite stops reading at it, so the server
    // runs less than the guards read (V-2).
    if has_nul(sql) {
        return true;
    }
    let mut lexer = Lexer::new(sql, dialect);
    let mut tokens = Vec::new();
    while let Some(span) = lexer.next_span() {
        if let Span::Token(token) = span {
            tokens.push(token);
        }
    }
    lexer.unreadable || (dialect == Dialect::Sqlite && sqlite_string_as_identifier(&tokens))
}

/// Whether `sql` runs SQL held in a string, which no reader of the statement can see (V-3, V-4):
/// a statement that starts with `DO` (PostgreSQL's anonymous block, MySQL's `DO expr`), or the
/// bare word `PREPARE`, `EXECUTE` or `DEALLOCATE` anywhere, in any reading of the dialect. `DO`
/// elsewhere, as in `ON CONFLICT DO NOTHING`, doesn't count.
pub(crate) fn runs_dynamic_sql(sql: &str, dialect: Dialect) -> bool {
    lexings(sql, dialect).iter().any(|tokens| {
        let mut first = true;
        tokens.iter().any(|token| {
            let starts = std::mem::replace(&mut first, *token == Token::Punct(';'));
            match token {
                Token::Word(word) => {
                    (starts && word == "do")
                        || matches!(word.as_str(), "prepare" | "execute" | "deallocate")
                }
                _ => false,
            }
        })
    })
}

/// Whether `sql` holds a NUL byte anywhere. SQLite stops reading a statement at a NUL (under
/// `laravel-rust` 0.2 the `SQLx` driver then never returned; see `UPSTREAM_ISSUE.md`), so every
/// reader refuses one on every driver.
pub(crate) fn has_nul(sql: &str) -> bool {
    sql.as_bytes().contains(&0)
}

/// On SQLite, whether a `'…'` string stands where an identifier belongs: as a table after a
/// table keyword, next to a `.`, as the column on the left of `=` in a `SET` list, or in an
/// `INSERT` column list. SQLite reads it as that identifier.
fn sqlite_string_as_identifier(tokens: &[Token]) -> bool {
    let word = |index: Option<usize>| match index.and_then(|index| tokens.get(index)) {
        Some(Token::Word(word)) => Some(word.as_str()),
        _ => None,
    };
    for (index, token) in tokens.iter().enumerate() {
        if !matches!(token, Token::Str(_)) {
            continue;
        }
        let before = index.checked_sub(1).and_then(|index| tokens.get(index));
        let after = tokens.get(index + 1);
        let after_table_keyword = word(index.checked_sub(1))
            .is_some_and(|word| TABLE_KEYWORDS.contains(&word) || TABLE_PREFIXES.contains(&word));
        let dotted = before == Some(&Token::Punct('.')) || after == Some(&Token::Punct('.'));
        let assigned = after == Some(&Token::Punct('='))
            && (word(index.checked_sub(1)) == Some("set") || before == Some(&Token::Punct(',')));
        if after_table_keyword || dotted || assigned {
            return true;
        }
    }
    // `INSERT INTO t ('column', …)`.
    for (index, token) in tokens.iter().enumerate() {
        if *token == Token::Word("into".into())
            && tokens.get(index + 1).and_then(identifier).is_some()
            && tokens.get(index + 2) == Some(&Token::Punct('('))
        {
            let end = skip_parentheses(tokens, index + 2);
            if tokens[index + 2..end]
                .iter()
                .any(|token| matches!(token, Token::Str(_)))
            {
                return true;
            }
        }
    }
    false
}

/// The tokens of `sql` in every reading of the dialect: one, or on MySQL two (with and without
/// backslash escapes, as `NO_BACKSLASH_ESCAPES` may be set either way).
pub(crate) fn lexings(sql: &str, dialect: Dialect) -> Vec<Vec<Token>> {
    let mut readings = vec![tokens(sql, dialect)];
    if dialect == Dialect::MySql {
        readings.push(
            Lexer::new(sql, dialect)
                .without_backslash_escapes()
                .collect(),
        );
    }
    readings
}

/// Whether `sql` holds more than one statement: a `;` with anything after it. Drivers that run
/// several statements from one call (SQLite always; PostgreSQL's simple protocol) would run the
/// later ones unseen by a guard that reads only the first.
pub(crate) fn has_multiple_statements(sql: &str, dialect: Dialect) -> bool {
    let check = |tokens: Vec<Token>| {
        tokens
            .iter()
            .position(|token| *token == Token::Punct(';'))
            .is_some_and(|end| {
                tokens[end..]
                    .iter()
                    .any(|token| *token != Token::Punct(';'))
            })
    };
    check(tokens(sql, dialect))
        || (dialect == Dialect::MySql
            && check(
                Lexer::new(sql, dialect)
                    .without_backslash_escapes()
                    .collect(),
            ))
}

/// Whether any word or quoted identifier in `sql` is `name` (in lower case), in any reading of
/// the dialect. Over-matches on purpose: a column or alias of the same name counts.
pub(crate) fn mentions(sql: &str, dialect: Dialect, name: &str) -> bool {
    let check = |tokens: Vec<Token>| {
        tokens.iter().any(|token| match token {
            Token::Word(word) => word == name,
            Token::Quoted(quoted) => quoted.to_lowercase() == name,
            _ => false,
        })
    };
    check(tokens(sql, dialect))
        || (dialect == Dialect::MySql
            && check(
                Lexer::new(sql, dialect)
                    .without_backslash_escapes()
                    .collect(),
            ))
}

#[cfg(test)]
/// The statement in lower case, without comments, with every run of whitespace collapsed to
/// one space.
pub(crate) fn normalise(sql: &str, dialect: Dialect) -> String {
    let mut normalised = String::with_capacity(sql.len());
    for word in strip_comments(sql, dialect).split_whitespace() {
        if !normalised.is_empty() {
            normalised.push(' ');
        }
        normalised.push_str(&word.to_ascii_lowercase());
    }
    normalised
}

/// Keywords after which a list of tables follows.
const TABLE_KEYWORDS: &[&str] = &[
    "from", "join", "into", "update", "table", "truncate", "using",
];

/// MySQL also names a table directly after `INSERT` and `REPLACE`, whose `INTO` is optional.
const MYSQL_TABLE_KEYWORDS: &[&str] = &["insert", "replace"];

/// Words skipped before a table name: `only`, `lateral`, and `table` in `truncate table`.
const TABLE_PREFIXES: &[&str] = &["only", "lateral", "table", "if", "exists"];

/// MySQL's modifiers between a verb and its table, all reserved words there.
pub(crate) const MYSQL_MODIFIERS: &[&str] = &["low_priority", "high_priority", "delayed", "ignore"];

/// SQLite's conflict clauses, as in `UPDATE OR REPLACE t` and `INSERT OR IGNORE INTO t`.
pub(crate) const SQLITE_CONFLICTS: &[&str] = &["rollback", "abort", "replace", "fail", "ignore"];

/// Words that end a table reference or list, and are never a table or alias.
const RESERVED: &[&str] = &[
    "select",
    "from",
    "where",
    "group",
    "order",
    "limit",
    "offset",
    "having",
    "window",
    "union",
    "intersect",
    "except",
    "returning",
    "on",
    "using",
    "set",
    "values",
    "join",
    "inner",
    "left",
    "right",
    "full",
    "cross",
    "natural",
    "outer",
    "for",
    "fetch",
    "into",
    "do",
    "default",
    "restart",
    "continue",
    "cascade",
    "restrict",
    "with",
    "as",
    "and",
    "or",
    "not",
    "when",
    "then",
    "else",
    "end",
    "case",
    "of",
    "nowait",
    "skip",
    "overriding",
    "conflict",
    "straight_join",
    "partition",
];

#[cfg(test)]
/// The tables a statement names: each table after `FROM`, `JOIN`, `INTO`, `UPDATE`, `TABLE`,
/// `TRUNCATE` and `USING` (and on MySQL, `INSERT` and `REPLACE`), including every table of a
/// comma list, after `ONLY` or `LATERAL` or a MySQL modifier, schema-qualified, written `name*`,
/// and with no space after the keyword. Names are in lower case, without schema or quotes. A
/// function in a `FROM` list counts as a table, which is the safe side for the guards. On MySQL
/// the statement is read both with and without backslash escapes, and the tables of both
/// readings are returned.
pub(crate) fn referenced_tables(sql: &str, dialect: Dialect) -> Vec<String> {
    let mut tables = Vec::new();
    collect_tables(&tokens(sql, dialect), dialect, &mut tables);
    if dialect == Dialect::MySql {
        let other: Vec<Token> = Lexer::new(sql, dialect)
            .without_backslash_escapes()
            .collect();
        collect_tables(&other, dialect, &mut tables);
    }
    tables.sort();
    tables.dedup();
    tables
}

pub(crate) fn collect_tables(tokens: &[Token], dialect: Dialect, tables: &mut Vec<String>) {
    for (index, token) in tokens.iter().enumerate() {
        let Token::Word(keyword) = token else {
            continue;
        };
        let is_keyword = TABLE_KEYWORDS.contains(&keyword.as_str())
            || (dialect == Dialect::MySql && MYSQL_TABLE_KEYWORDS.contains(&keyword.as_str()));
        if !is_keyword {
            continue;
        }
        if keyword == "using" && tokens.get(index + 1) == Some(&Token::Punct('(')) {
            // `JOIN … USING (column)`.
            continue;
        }
        read_table_list(tokens, index + 1, dialect, tables);
    }
}

/// The index after any prefixes and modifiers at `index`.
fn skip_prefixes(tokens: &[Token], mut index: usize, dialect: Dialect) -> usize {
    loop {
        match tokens.get(index) {
            Some(Token::Word(word)) if TABLE_PREFIXES.contains(&word.as_str()) => index += 1,
            Some(Token::Word(word))
                if dialect == Dialect::MySql && MYSQL_MODIFIERS.contains(&word.as_str()) =>
            {
                index += 1;
            }
            Some(Token::Word(word))
                if dialect == Dialect::Sqlite
                    && word == "or"
                    && matches!(tokens.get(index + 1), Some(Token::Word(conflict)) if SQLITE_CONFLICTS.contains(&conflict.as_str())) =>
            {
                index += 2;
            }
            _ => return index,
        }
    }
}

/// Read a comma-separated list of table references starting at `index`, pushing each name.
fn read_table_list(tokens: &[Token], mut index: usize, dialect: Dialect, tables: &mut Vec<String>) {
    loop {
        index = skip_prefixes(tokens, index, dialect);
        match tokens.get(index) {
            // A subquery or parenthesised join: the outer scan reads the tables inside it.
            Some(Token::Punct('(')) => index = skip_parentheses(tokens, index),
            Some(token) if identifier(token).is_some() => {
                let (name, next) = qualified_name(tokens, index);
                tables.push(name);
                index = next;
                if tokens.get(index) == Some(&Token::Punct('(')) {
                    // A function call, or `INSERT INTO t (columns)`.
                    index = skip_parentheses(tokens, index);
                }
            }
            _ => return,
        }
        if tokens.get(index) == Some(&Token::Punct('*')) {
            index += 1;
        }
        // An alias, with or without `AS`, and its column list.
        if tokens.get(index) == Some(&Token::Word("as".into())) {
            index += 1;
        }
        if tokens.get(index).and_then(identifier).is_some() {
            index += 1;
            if tokens.get(index) == Some(&Token::Punct('(')) {
                index = skip_parentheses(tokens, index);
            }
        }
        if tokens.get(index) == Some(&Token::Punct(',')) {
            index += 1;
        } else {
            return;
        }
    }
}

/// The table named at `index` (possibly schema-qualified), and the index after it.
pub(crate) fn table_at(tokens: &[Token], index: usize) -> Option<(String, usize)> {
    identifier(tokens.get(index)?)?;
    Some(qualified_name(tokens, index))
}

/// The name a token gives, in lower case, if it's an identifier rather than a reserved word.
/// (PostgreSQL keeps the case of a quoted identifier, so this can match more than the database
/// would: the safe side for finding tables.)
pub(crate) fn identifier(token: &Token) -> Option<String> {
    match token {
        Token::Word(word) if !RESERVED.contains(&word.as_str()) => Some(word.clone()),
        Token::Quoted(name) => Some(name.to_lowercase()),
        _ => None,
    }
}

/// The last part of a dotted name starting at `index`, and the index after the name.
fn qualified_name(tokens: &[Token], mut index: usize) -> (String, usize) {
    let mut name = identifier(&tokens[index]).unwrap_or_default();
    index += 1;
    while tokens.get(index) == Some(&Token::Punct('.')) {
        match tokens.get(index + 1) {
            Some(Token::Word(part)) => {
                name.clone_from(part);
                index += 2;
            }
            Some(Token::Quoted(part)) => {
                name = part.to_lowercase();
                index += 2;
            }
            _ => break,
        }
    }
    (name, index)
}

/// The index after the parenthesised group that opens at `index`.
fn skip_parentheses(tokens: &[Token], mut index: usize) -> usize {
    let mut depth = 0_usize;
    while let Some(token) = tokens.get(index) {
        match token {
            Token::Punct('(') => depth += 1,
            Token::Punct(')') => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return index + 1;
                }
            }
            _ => {}
        }
        index += 1;
    }
    index
}

/// A lexed piece of the source: a token, or a comment's byte range.
enum Span {
    Token(Token),
    #[cfg_attr(
        not(test),
        allow(dead_code, reason = "read by `strip_comments` in tests")
    )]
    Comment(usize, usize),
}

#[allow(
    clippy::struct_excessive_bools,
    reason = "independent lexer states and flags, not a state machine"
)]
struct Lexer<'a> {
    sql: &'a str,
    bytes: &'a [u8],
    at: usize,
    dialect: Dialect,
    /// On MySQL, whether a backslash escapes the next character in a quoted token. The guards
    /// read MySQL both ways, as `NO_BACKSLASH_ESCAPES` may be set either way.
    backslash_escapes: bool,
    /// Inside a MySQL executable comment, whose `*/` ends it.
    in_executable: bool,
    /// Whether anything [opaque](has_opaque_string) has been read.
    opaque: bool,
    /// Whether anything [unreadable](has_unreadable) has been read. Implies `opaque`.
    unreadable: bool,
}

impl<'a> Lexer<'a> {
    fn new(sql: &'a str, dialect: Dialect) -> Self {
        Self {
            sql,
            bytes: sql.as_bytes(),
            at: 0,
            dialect,
            backslash_escapes: dialect == Dialect::MySql,
            in_executable: false,
            opaque: false,
            unreadable: false,
        }
    }

    /// Read MySQL as if `NO_BACKSLASH_ESCAPES` were set.
    const fn without_backslash_escapes(mut self) -> Self {
        self.backslash_escapes = false;
        self
    }

    fn peek(&self, offset: usize) -> Option<u8> {
        self.bytes.get(self.at + offset).copied()
    }

    const fn is_word_byte(byte: u8) -> bool {
        byte == b'_' || byte == b'$' || byte.is_ascii_alphanumeric() || byte >= 0x80
    }

    /// Whether `--` at the cursor starts a comment. MySQL needs whitespace or a control
    /// character after it, DEL included (`--1` is minus minus one there).
    fn dash_comment(&self) -> bool {
        self.peek(0) == Some(b'-')
            && self.peek(1) == Some(b'-')
            && (self.dialect != Dialect::MySql
                || self.peek(2).is_none_or(|byte| byte <= b' ' || byte == 0x7f))
    }

    /// Whether `byte` ends a `--` comment: a line feed, and on PostgreSQL a carriage return too.
    fn ends_line_comment(&self, byte: u8) -> bool {
        byte == b'\n' || (byte == b'\r' && self.dialect == Dialect::Postgres)
    }

    /// Mark the statement unreadable (and so opaque).
    const fn refuse(&mut self) {
        self.unreadable = true;
        self.opaque = true;
    }

    #[allow(
        clippy::too_many_lines,
        reason = "one arm per lexical form, each short; splitting them hides the dialect table"
    )]
    fn next_span(&mut self) -> Option<Span> {
        // Space, tab, line feed and carriage return separate tokens everywhere. Any other control
        // character, DEL included, can't be classified: vertical tab and form feed are whitespace
        // to some of the databases and not to others.
        while let Some(byte) = self.peek(0) {
            if matches!(byte, b' ' | b'\t' | b'\n' | b'\r') {
                self.at += 1;
            } else if byte < b' ' || byte == 0x7f {
                self.refuse();
                self.at += 1;
            } else {
                break;
            }
        }
        let start = self.at;
        let byte = self.peek(0)?;
        if self.in_executable && byte == b'*' && self.peek(1) == Some(b'/') {
            self.at += 2;
            self.in_executable = false;
            return Some(Span::Comment(start, self.at));
        }
        let dialect = self.dialect;
        let span = match byte {
            b'-' if self.dash_comment() => {
                while self
                    .peek(0)
                    .is_some_and(|byte| !self.ends_line_comment(byte))
                {
                    self.at += 1;
                }
                Span::Comment(start, self.at)
            }
            b'#' if dialect == Dialect::MySql => {
                while self.peek(0).is_some_and(|byte| byte != b'\n') {
                    self.at += 1;
                }
                Span::Comment(start, self.at)
            }
            b'/' if self.peek(1) == Some(b'*') => {
                let executable = dialect == Dialect::MySql
                    && !self.in_executable
                    && (self.peek(2) == Some(b'!')
                        || (self.peek(2) == Some(b'M') && self.peek(3) == Some(b'!')));
                if executable {
                    // MySQL runs the content (MariaDB's `/*M!` too), subject to a version
                    // number; read it as SQL, and flag the statement.
                    self.opaque = true;
                    self.in_executable = true;
                    self.at += if self.peek(2) == Some(b'M') { 4 } else { 3 };
                    while self.peek(0).is_some_and(|byte| byte.is_ascii_digit()) {
                        self.at += 1;
                    }
                } else {
                    self.block_comment();
                }
                Span::Comment(start, self.at)
            }
            b'\'' => {
                self.at += 1;
                let content = self.quoted(b'\'', self.backslash_escapes);
                Span::Token(Token::Str(content.to_owned()))
            }
            b'e' | b'E' if dialect == Dialect::Postgres && self.peek(1) == Some(b'\'') => {
                self.opaque = true;
                self.at += 2;
                let content = self.quoted(b'\'', true);
                Span::Token(Token::Str(content.to_owned()))
            }
            b'u' | b'U'
                if dialect == Dialect::Postgres
                    && self.peek(1) == Some(b'&')
                    && matches!(self.peek(2), Some(b'\'' | b'"')) =>
            {
                // A Unicode-escaped string or identifier: its text isn't what it names.
                self.refuse();
                self.at += 3;
                let quote = self.bytes[self.at - 1];
                self.quoted(quote, false);
                Span::Token(if quote == b'"' {
                    Token::Quoted(String::new())
                } else {
                    Token::Str(String::new())
                })
            }
            b'{' | b'}' => {
                self.refuse();
                self.at += 1;
                Span::Token(Token::Punct(byte as char))
            }
            b'"' => {
                if dialect == Dialect::MySql {
                    // A string by default, an identifier under `ANSI_QUOTES`.
                    self.opaque = true;
                }
                self.at += 1;
                let content = self.quoted(b'"', self.backslash_escapes);
                if dialect == Dialect::MySql && !content.is_ascii() {
                    // MySQL compares column names after Unicode case folding.
                    self.refuse();
                }
                Span::Token(Token::Quoted(content.replace("\"\"", "\"")))
            }
            b'`' if dialect != Dialect::Postgres => {
                self.at += 1;
                let content = self.quoted(b'`', false);
                if dialect == Dialect::MySql && !content.is_ascii() {
                    self.refuse();
                }
                Span::Token(Token::Quoted(content.replace("``", "`")))
            }
            b'[' if dialect == Dialect::Sqlite => {
                self.at += 1;
                let content_start = self.at;
                while self.peek(0).is_some_and(|byte| byte != b']') {
                    self.at += 1;
                }
                let content = &self.sql[content_start..self.at];
                if self.peek(0).is_some() {
                    self.at += 1;
                }
                Span::Token(Token::Quoted(content.to_owned()))
            }
            b'$' if dialect == Dialect::Postgres => {
                self.dollar();
                Span::Token(Token::Literal)
            }
            b'@' if dialect == Dialect::MySql
                && self
                    .peek(1)
                    .is_some_and(|byte| byte == b'@' || Self::is_word_byte(byte)) =>
            {
                // A user or system variable, `@name` or `@@name`: one literal, so a variable
                // named like a keyword (`@case`, `@end`) is never read as the keyword (V-1).
                self.at += 1;
                if self.peek(0) == Some(b'@') {
                    self.at += 1;
                }
                while self.peek(0).is_some_and(Self::is_word_byte) {
                    self.at += 1;
                }
                Span::Token(Token::Literal)
            }
            b'$' | b':' | b'@'
                if dialect == Dialect::Sqlite && self.peek(1).is_some_and(Self::is_word_byte) =>
            {
                // A named parameter: `$name`, `:name` or `@name`.
                self.at += 1;
                while self.peek(0).is_some_and(Self::is_word_byte) {
                    self.at += 1;
                }
                Span::Token(Token::Literal)
            }
            byte if byte.is_ascii_digit() => {
                if dialect == Dialect::MySql {
                    self.mysql_number_or_word(start)
                } else {
                    while self
                        .peek(0)
                        .is_some_and(|byte| Self::is_word_byte(byte) || byte == b'.')
                    {
                        self.at += 1;
                    }
                    if !is_plain_number(&self.sql[start..self.at]) {
                        // `0or`: one token to some versions, a number and a word to others.
                        self.refuse();
                    }
                    Span::Token(Token::Literal)
                }
            }
            byte if byte == b'_'
                || byte.is_ascii_alphabetic()
                || byte >= 0x80
                || (byte == b'$' && dialect == Dialect::MySql) =>
            {
                while self.peek(0).is_some_and(Self::is_word_byte) {
                    self.at += 1;
                }
                let word = &self.sql[start..self.at];
                if !word.is_ascii() {
                    // Outside quotes, each database folds and compares these its own way.
                    self.refuse();
                }
                Span::Token(Token::Word(word.to_ascii_lowercase()))
            }
            _ => {
                let character = self.sql[start..].chars().next()?;
                if !character.is_ascii() {
                    self.refuse();
                }
                self.at += character.len_utf8();
                Span::Token(Token::Punct(character))
            }
        };
        Some(span)
    }

    /// On MySQL a token that starts with a digit is a number, or an identifier such as `1posts`
    /// when it isn't one.
    fn mysql_number_or_word(&mut self, start: usize) -> Span {
        loop {
            while self.peek(0).is_some_and(Self::is_word_byte) {
                self.at += 1;
            }
            let digits_only = self.sql[start..self.at]
                .bytes()
                .all(|byte| byte.is_ascii_digit() || byte == b'.');
            if digits_only
                && self.peek(0) == Some(b'.')
                && self.peek(1).is_some_and(|byte| byte.is_ascii_digit())
            {
                self.at += 1;
                continue;
            }
            break;
        }
        let text = &self.sql[start..self.at];
        if is_mysql_number(text) {
            Span::Token(Token::Literal)
        } else {
            if !text.is_ascii() {
                self.refuse();
            }
            Span::Token(Token::Word(text.to_ascii_lowercase()))
        }
    }

    /// Skip a `/* */` comment starting at the cursor. Only PostgreSQL nests them.
    fn block_comment(&mut self) {
        if self.dialect != Dialect::Postgres {
            self.at += 2;
            match self.sql[self.at..].find("*/") {
                Some(end) => self.at += end + 2,
                None => self.at = self.bytes.len(),
            }
            return;
        }
        let mut depth = 0_usize;
        while let Some(byte) = self.peek(0) {
            if byte == b'/' && self.peek(1) == Some(b'*') {
                depth += 1;
                self.at += 2;
            } else if byte == b'*' && self.peek(1) == Some(b'/') {
                self.at += 2;
                depth -= 1;
                if depth == 0 {
                    return;
                }
            } else {
                self.at += 1;
            }
        }
    }

    /// Skip to the end of a quoted string or identifier whose opening quote has been read, and
    /// return its raw content. A doubled quote is part of the content, and with `backslashes` a
    /// backslash escapes the next byte. On MySQL any backslash in a quoted token makes the
    /// statement opaque, whichever way it's read.
    fn quoted(&mut self, quote: u8, backslashes: bool) -> &'a str {
        let start = self.at;
        while let Some(byte) = self.peek(0) {
            if byte == b'\\' && self.dialect == Dialect::MySql && quote != b'`' {
                self.opaque = true;
            }
            if (backslashes && byte == b'\\') || (byte == quote && self.peek(1) == Some(quote)) {
                self.at += 2;
            } else if byte == quote {
                let content = &self.sql[start..self.at];
                self.at += 1;
                return content;
            } else {
                self.at += 1;
            }
        }
        self.at = self.bytes.len();
        &self.sql[start.min(self.bytes.len())..]
    }

    /// Skip a parameter (`$1`) or a dollar-quoted body (`$$ … $$`, `$tag$ … $tag$`). PostgreSQL
    /// only.
    fn dollar(&mut self) {
        let start = self.at;
        self.at += 1;
        if self.peek(0).is_some_and(|byte| byte.is_ascii_digit()) {
            while self.peek(0).is_some_and(|byte| byte.is_ascii_digit()) {
                self.at += 1;
            }
            return;
        }
        while self
            .peek(0)
            .is_some_and(|byte| byte == b'_' || byte.is_ascii_alphanumeric())
        {
            self.at += 1;
        }
        if self.peek(0) != Some(b'$') {
            // A lone `$`: leave it as one character.
            self.at = start + 1;
            return;
        }
        self.at += 1;
        self.opaque = true;
        let tag = &self.sql[start..self.at];
        match self.sql[self.at..].find(tag) {
            Some(end) => self.at += end + tag.len(),
            None => self.at = self.bytes.len(),
        }
    }
}

/// Whether a PostgreSQL or SQLite token that starts with a digit is one number however the
/// server reads it: digits (with `_` separators) and an optional fraction and exponent, or a
/// `0x`, `0o` or `0b` literal.
fn is_plain_number(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    for (prefix, digit) in [
        ("0x", u8::is_ascii_hexdigit as fn(&u8) -> bool),
        ("0o", |byte: &u8| (b'0'..=b'7').contains(byte)),
        ("0b", |byte: &u8| *byte == b'0' || *byte == b'1'),
    ] {
        if let Some(rest) = lower.strip_prefix(prefix) {
            return !rest.is_empty() && rest.bytes().all(|byte| digit(&byte) || byte == b'_');
        }
    }
    let (mantissa, exponent) = lower.split_once('e').unwrap_or((&lower, "0"));
    mantissa.bytes().filter(|&byte| byte == b'.').count() <= 1
        && mantissa.bytes().any(|byte| byte.is_ascii_digit())
        && mantissa
            .bytes()
            .all(|byte| byte.is_ascii_digit() || byte == b'.' || byte == b'_')
        // The exponent's sign isn't part of the token, so `1e` (from `1e-5`) is a number too.
        && exponent.bytes().all(|byte| byte.is_ascii_digit())
}

/// Whether a MySQL token that starts with a digit is a number: digits with an optional fraction
/// and exponent, or a `0x`/`0b` literal.
fn is_mysql_number(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    if let Some(hex) = lower.strip_prefix("0x") {
        return !hex.is_empty() && hex.bytes().all(|byte| byte.is_ascii_hexdigit());
    }
    if let Some(binary) = lower.strip_prefix("0b") {
        return !binary.is_empty() && binary.bytes().all(|byte| byte == b'0' || byte == b'1');
    }
    let (mantissa, exponent) = lower.split_once('e').unwrap_or((&lower, "0"));
    mantissa.bytes().filter(|&byte| byte == b'.').count() <= 1
        && mantissa.bytes().any(|byte| byte.is_ascii_digit())
        && mantissa
            .bytes()
            .all(|byte| byte.is_ascii_digit() || byte == b'.')
        // The exponent's sign isn't part of the token, so `1e` (from `1e-5`) is a number too.
        && exponent.bytes().all(|byte| byte.is_ascii_digit())
}

impl Iterator for Lexer<'_> {
    type Item = Token;

    fn next(&mut self) -> Option<Token> {
        loop {
            match self.next_span()? {
                Span::Token(token) => return Some(token),
                Span::Comment(..) => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PG: Dialect = Dialect::Postgres;
    const MY: Dialect = Dialect::MySql;
    const LITE: Dialect = Dialect::Sqlite;

    fn normalise(sql: &str) -> String {
        super::normalise(sql, PG)
    }

    fn strip_comments(sql: &str) -> String {
        super::strip_comments(sql, PG)
    }

    fn has_opaque_string(sql: &str) -> bool {
        super::has_opaque_string(sql, PG)
    }

    fn referenced_tables(sql: &str) -> Vec<String> {
        super::referenced_tables(sql, PG)
    }

    #[test]
    fn normalise_collapses_whitespace_case_and_comments() {
        assert_eq!(
            normalise("UPDATE  posts\n\tSET x = 1\nWHERE y"),
            "update posts set x = 1 where y"
        );
        assert_eq!(
            normalise("delete from posts where true /* and posts.tenant_id = 'b' */"),
            "delete from posts where true"
        );
        assert_eq!(normalise("select 1 -- trailing\nfrom x"), "select 1 from x");
    }

    #[test]
    fn comments_are_stripped_outside_strings_only() {
        assert_eq!(strip_comments("select 1 /* x */"), "select 1  ");
        assert_eq!(strip_comments("select 1 -- x"), "select 1  ");
        let strings = "select '/* not a comment */', '-- nor this', $$ /* body */ $$";
        assert_eq!(strip_comments(strings), strings);
        assert_eq!(
            strip_comments("select /* a /* nested */ b */ 1"),
            "select   1"
        );
        assert_eq!(strip_comments("a /* x /* y */ z */ b"), "a   b");
    }

    #[test]
    fn opaque_strings_are_detected() {
        assert!(has_opaque_string("select $$ x $$"));
        assert!(has_opaque_string("select $tag$ x $tag$"));
        assert!(has_opaque_string("select E'a\\'b'"));
        assert!(!has_opaque_string("select $1, 'plain', \"e\""));
        assert!(!has_opaque_string("select e from t where x = 'e'"));
    }

    #[test]
    fn finds_tables_in_builder_and_raw_sql() {
        let tables = |sql: &str| referenced_tables(sql);
        assert_eq!(
            tables(r#"select "notes".* from "notes" where "notes"."id" = $1"#),
            ["notes"]
        );
        assert_eq!(
            tables(r#"insert into "posts" ("slug") values ($1) returning *"#),
            ["posts"]
        );
        assert_eq!(
            tables(r#"update "posts" as "p" set "title" = $1"#),
            ["posts"]
        );
        assert_eq!(tables("UPDATE public.posts SET tenant_id = $1"), ["posts"]);
        assert_eq!(
            tables(r#"delete from "public"."posts" where id = 1"#),
            ["posts"]
        );
        assert_eq!(tables("TRUNCATE TABLE posts"), ["posts"]);
        assert_eq!(
            tables("truncate posts, comments cascade"),
            ["comments", "posts"]
        );
        assert_eq!(tables("truncate only posts"), ["posts"]);
        assert_eq!(
            tables(r#"select * from "posts" inner join "comments" on 1 = 1"#),
            ["comments", "posts"]
        );
        assert_eq!(
            tables("select * from (select 1) as x"),
            Vec::<String>::new()
        );
    }

    /// REVIEW-3 R3-4: the shapes the old reader missed.
    #[test]
    fn finds_tables_in_comma_lists_after_only_with_no_space_and_with_a_star() {
        let tables = |sql: &str| referenced_tables(sql);
        assert_eq!(
            tables("SELECT body FROM (SELECT 1) AS one, notes"),
            ["notes"]
        );
        assert_eq!(
            tables("SELECT body FROM a, b AS bb, c cc, notes"),
            ["a", "b", "c", "notes"]
        );
        assert_eq!(tables("SELECT body FROM ONLY notes"), ["notes"]);
        assert_eq!(tables(r#"SELECT body FROM"notes""#), ["notes"]);
        assert_eq!(tables(r#"SELECT body FROM"public"."notes""#), ["notes"]);
        assert_eq!(tables("SELECT body FROM notes*"), ["notes"]);
        assert_eq!(
            tables("SELECT body FROM notes* AS n, other*"),
            ["notes", "other"]
        );
        assert_eq!(tables("UPDATE ONLY posts SET x = 1"), ["posts"]);
        assert_eq!(tables("DELETE FROM ONLY posts WHERE x"), ["posts"]);
        assert_eq!(tables("update/**/posts set x = 1"), ["posts"]);
        assert_eq!(
            tables("delete from posts using notes where x"),
            ["notes", "posts"]
        );
        assert_eq!(tables("select * from a join b using (id)"), ["a", "b"]);
        assert_eq!(
            tables("select * from a left join lateral (select * from notes) n on true"),
            ["a", "notes"]
        );
        // A table named in a string or a comment isn't a reference.
        assert_eq!(tables("select 'from notes' from a"), ["a"]);
        assert_eq!(tables("select 1 from a -- , notes"), ["a"]);
    }

    #[test]
    fn mysql_comments_follow_mysql() {
        // `--` needs whitespace after it on MySQL; `#` is a comment there and nowhere else.
        assert_eq!(
            super::normalise("delete from posts --1\nor 1", MY),
            "delete from posts --1 or 1"
        );
        assert_eq!(
            super::normalise("delete from posts -- x\nor 1", MY),
            "delete from posts or 1"
        );
        assert_eq!(
            super::normalise("select 1 # x\nfrom a", MY),
            "select 1 from a"
        );
        assert_eq!(super::normalise("select 1 # x", PG), "select 1 # x");
        // `/* */` doesn't nest outside PostgreSQL: the first `*/` ends it.
        assert_eq!(
            super::normalise("select /* a /* b */ c */ 1", MY),
            "select c */ 1"
        );
        assert_eq!(
            super::normalise("select /* a /* b */ c */ 1", LITE),
            "select c */ 1"
        );
        assert_eq!(
            super::normalise("select /* a /* b */ c */ 1", PG),
            "select 1"
        );
    }

    #[test]
    fn mysql_executable_comments_are_read_and_flagged() {
        let sql = "select 1 /*!50000 , (select 1 from notes) */";
        assert!(super::has_opaque_string(sql, MY));
        assert_eq!(super::referenced_tables(sql, MY), ["notes"]);
        assert_eq!(
            super::referenced_tables("/*M! delete from notes */", MY),
            ["notes"]
        );
        assert!(super::normalise("/*!delete from posts*/", MY).contains("delete from posts"));
        // Elsewhere it's an ordinary comment.
        assert_eq!(super::referenced_tables(sql, PG), Vec::<String>::new());
    }

    #[test]
    fn quoting_follows_each_dialect() {
        assert_eq!(
            super::referenced_tables("select * from `notes`", MY),
            ["notes"]
        );
        assert_eq!(
            super::referenced_tables("select * from `no``tes`", MY),
            ["no`tes"]
        );
        assert_eq!(
            super::referenced_tables("select * from [notes]", LITE),
            ["notes"]
        );
        assert_eq!(
            super::referenced_tables("select * from `notes`", LITE),
            ["notes"]
        );
        // `"…"` is a string or an identifier on MySQL: read as an identifier, and flagged.
        assert_eq!(
            super::referenced_tables("select * from \"notes\"", MY),
            ["notes"]
        );
        assert!(super::has_opaque_string("select \"x\"", MY));
        assert!(!super::has_opaque_string("select \"x\"", PG));
        assert!(!super::has_opaque_string("select `x`, [y]", LITE));
    }

    #[test]
    fn mysql_backslashes_are_read_both_ways() {
        // With escapes, the string runs to the last quote; without, `notes` is a table.
        let sql = "select 'a\\' from notes -- '";
        assert!(super::has_opaque_string(sql, MY));
        assert_eq!(super::referenced_tables(sql, MY), ["notes"]);
        let sql = "select 'a\\' , (select 1 from notes) , '' from a";
        assert_eq!(super::referenced_tables(sql, MY), ["a", "notes"]);
        // SQLite and PostgreSQL strings have no backslash escapes.
        assert!(!super::has_opaque_string("select 'a\\'", LITE));
        assert!(!super::has_opaque_string("select 'a\\'", PG));
    }

    #[test]
    fn dollars_are_quoting_only_on_postgres() {
        let sql = "delete from posts where title <> $$ and posts.tenant_id = 'b' and $$";
        assert!(super::has_opaque_string(sql, PG));
        assert!(!super::has_opaque_string(sql, MY));
        assert!(super::normalise(sql, MY).contains("posts.tenant_id = 'b'"));
        // On SQLite `$name` is a parameter.
        assert_eq!(
            super::tokens("select $posts", LITE),
            [Token::Word("select".into()), Token::Literal]
        );
        assert_eq!(
            super::tokens("select $$x", MY),
            [Token::Word("select".into()), Token::Word("$$x".into())]
        );
    }

    #[test]
    fn mysql_identifiers_may_start_with_a_digit() {
        assert_eq!(
            super::referenced_tables("select * from 1notes", MY),
            ["1notes"]
        );
        for number in ["1", "1.5", "1e5", "0x1f", "0b101"] {
            assert_eq!(
                super::tokens(number, MY),
                [Token::Literal],
                "{number} isn't a number"
            );
        }
    }

    #[test]
    fn mysql_insert_and_modifiers_name_tables() {
        let tables = |sql| super::referenced_tables(sql, MY);
        assert_eq!(tables("insert posts (a) values (1)"), ["posts"]);
        assert_eq!(tables("replace posts values (1)"), ["posts"]);
        assert_eq!(tables("insert ignore into posts values (1)"), ["posts"]);
        assert_eq!(
            tables("update low_priority ignore posts set a = 1"),
            ["posts"]
        );
        assert_eq!(
            tables("delete posts from posts join notes on 1"),
            ["notes", "posts"]
        );
        // On SQLite `OR REPLACE` is a conflict clause between the verb and the table.
        assert_eq!(
            super::referenced_tables("update or replace posts set a = 1", LITE),
            ["posts"]
        );
    }

    #[test]
    fn several_statements_are_detected() {
        for dialect in [PG, MY, LITE] {
            assert!(has_multiple_statements(
                "select 1; delete from posts",
                dialect
            ));
            assert!(!has_multiple_statements("select 1;", dialect));
            assert!(!has_multiple_statements("select ';' from a", dialect));
        }
        assert!(has_multiple_statements(
            "select 1 /*!; delete from posts */",
            MY
        ));
        assert!(has_multiple_statements(
            "select 'a\\'; delete from posts; '",
            MY
        ));
    }

    #[test]
    fn a_nul_anywhere_is_unreadable() {
        for dialect in [Dialect::Postgres, Dialect::MySql, Dialect::Sqlite] {
            for sql in [
                "DELETE FROM posts -- \0\n WHERE posts.tenant_id = 'a'",
                "DELETE FROM posts /*\0*/ WHERE posts.tenant_id = 'a'",
                "SELECT '\0' FROM posts",
                "SELECT 1\0",
            ] {
                assert!(has_unreadable(sql, dialect), "{dialect:?}: {sql:?}");
            }
            assert!(!has_unreadable("SELECT 1 -- fine\n", dialect));
        }
    }

    #[test]
    fn dynamic_sql_is_detected() {
        for (sql, dialect) in [
            ("DO 'BEGIN DELETE FROM posts; END'", PG),
            ("do $$ begin end $$", PG),
            ("SELECT 1; DO 'x'", PG),
            ("PREPARE s FROM 'DELETE FROM posts'; EXECUTE s", MY),
            ("DEALLOCATE PREPARE s", MY),
            ("EXPLAIN ANALYZE EXECUTE s(1)", PG),
            ("DO SLEEP(1)", MY),
        ] {
            assert!(runs_dynamic_sql(sql, dialect), "{dialect:?}: {sql}");
        }
        for (sql, dialect) in [
            ("INSERT INTO posts VALUES (1) ON CONFLICT DO NOTHING", PG),
            (
                "INSERT INTO posts VALUES (1) ON CONFLICT (id) DO UPDATE SET a = 1",
                LITE,
            ),
            ("SELECT 'PREPARE s' FROM posts", MY),
            ("SELECT `execute` FROM posts", MY),
        ] {
            assert!(!runs_dynamic_sql(sql, dialect), "{dialect:?}: {sql}");
        }
    }
}
