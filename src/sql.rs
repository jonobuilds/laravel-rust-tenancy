//! A small, conservative reader for the SQL that query guards see.
//!
//! The guards see the statement's text but not its bound values. These helpers lex the text
//! (skipping comments, string literals and dollar-quoted bodies), find the tables a statement
//! names, and normalise it. They only need to recognise what the query builder and ordinary
//! hand-written SQL produce. Anything they can't read must be treated as unknown by the caller,
//! never as safe.

/// One lexical token of a statement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Token {
    /// A bare word, in lower case: a keyword or an unquoted identifier.
    Word(String),
    /// A double-quoted identifier, unquoted and in lower case. (PostgreSQL keeps the case of a
    /// quoted identifier, so this can match more than the database would: the safe side.)
    Quoted(String),
    /// A string, number, parameter or dollar-quoted body. Its content is never read.
    Literal,
    /// Any other character, such as `,`, `(`, `)`, `.`, `*` or `;`.
    Punct(char),
}

/// The tokens of `sql`, without whitespace or comments. `--` comments run to the end of the line
/// and `/* */` comments nest, as in PostgreSQL. An unterminated string, identifier or comment
/// swallows the rest of the statement, which the database would reject anyway.
pub(crate) fn tokens(sql: &str) -> Vec<Token> {
    Lexer::new(sql).collect()
}

/// `sql` with every comment replaced by a space, and strings and identifiers left as they are.
pub(crate) fn strip_comments(sql: &str) -> String {
    let mut lexer = Lexer::new(sql);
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

/// Whether `sql` has a dollar-quoted body (`$$ … $$`, `$tag$ … $tag$`) or an escape string
/// (`E'…'`). The guards' text matching only understands plain `'…'` strings, so a statement with
/// either can't be read reliably.
pub(crate) fn has_opaque_string(sql: &str) -> bool {
    let mut lexer = Lexer::new(sql);
    while lexer.next_span().is_some() {}
    lexer.opaque_string
}

/// The statement in lower case, without comments, with every run of whitespace collapsed to
/// one space.
pub(crate) fn normalise(sql: &str) -> String {
    let mut normalised = String::with_capacity(sql.len());
    for word in strip_comments(sql).split_whitespace() {
        if !normalised.is_empty() {
            normalised.push(' ');
        }
        normalised.push_str(&word.to_ascii_lowercase());
    }
    normalised
}

/// `identifier` without its quotes, and without any schema in front of it, so that `"public"."posts"`,
/// `public.posts`, `"posts"` and `posts` are all `posts`.
pub(crate) fn bare_identifier(identifier: &str) -> String {
    let last = identifier.rsplit('.').next().unwrap_or(identifier);
    last.trim_matches(|c| c == '"' || c == '`' || c == '[' || c == ']')
        .to_ascii_lowercase()
}

/// Keywords after which a list of tables follows.
const TABLE_KEYWORDS: &[&str] = &[
    "from", "join", "into", "update", "table", "truncate", "using",
];

/// Words skipped before a table name: `only`, `lateral`, and `table` in `truncate table`.
const TABLE_PREFIXES: &[&str] = &["only", "lateral", "table", "if", "exists"];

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
];

/// The tables a statement names: each table after `FROM`, `JOIN`, `INTO`, `UPDATE`, `TABLE`,
/// `TRUNCATE` and `USING`, including every table of a comma list, after `ONLY` or `LATERAL`,
/// schema-qualified, written `name*`, and with no space after the keyword. Names are in lower
/// case, without schema or quotes. A function in a `FROM` list counts as a table, which is the
/// safe side for the guards.
pub(crate) fn referenced_tables(sql: &str) -> Vec<String> {
    let tokens = tokens(sql);
    let mut tables = Vec::new();
    for (index, token) in tokens.iter().enumerate() {
        let Token::Word(keyword) = token else {
            continue;
        };
        if !TABLE_KEYWORDS.contains(&keyword.as_str()) {
            continue;
        }
        if keyword == "using" && tokens.get(index + 1) == Some(&Token::Punct('(')) {
            // `JOIN … USING (column)`.
            continue;
        }
        read_table_list(&tokens, index + 1, &mut tables);
    }
    tables.sort();
    tables.dedup();
    tables
}

/// Read a comma-separated list of table references starting at `index`, pushing each name.
fn read_table_list(tokens: &[Token], mut index: usize, tables: &mut Vec<String>) {
    loop {
        while matches!(tokens.get(index), Some(Token::Word(word)) if TABLE_PREFIXES.contains(&word.as_str()))
        {
            index += 1;
        }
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

/// The name a token gives, if it's an identifier rather than a reserved word.
fn identifier(token: &Token) -> Option<&str> {
    match token {
        Token::Word(word) if !RESERVED.contains(&word.as_str()) => Some(word),
        Token::Quoted(name) => Some(name),
        _ => None,
    }
}

/// The last part of a dotted name starting at `index`, and the index after the name.
fn qualified_name(tokens: &[Token], mut index: usize) -> (String, usize) {
    let mut name = identifier(&tokens[index]).unwrap_or_default().to_owned();
    index += 1;
    while tokens.get(index) == Some(&Token::Punct('.')) {
        match tokens.get(index + 1) {
            Some(Token::Word(part) | Token::Quoted(part)) => {
                name.clone_from(part);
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
    Comment(usize, usize),
}

struct Lexer<'a> {
    sql: &'a str,
    bytes: &'a [u8],
    at: usize,
    /// Whether a dollar-quoted body or an `E'…'` string has been read.
    opaque_string: bool,
}

impl<'a> Lexer<'a> {
    fn new(sql: &'a str) -> Self {
        Self {
            sql,
            bytes: sql.as_bytes(),
            at: 0,
            opaque_string: false,
        }
    }

    fn peek(&self, offset: usize) -> Option<u8> {
        self.bytes.get(self.at + offset).copied()
    }

    fn next_span(&mut self) -> Option<Span> {
        while self.peek(0).is_some_and(|byte| byte.is_ascii_whitespace()) {
            self.at += 1;
        }
        let start = self.at;
        let byte = self.peek(0)?;
        let span = match byte {
            b'-' if self.peek(1) == Some(b'-') => {
                while self.peek(0).is_some_and(|byte| byte != b'\n') {
                    self.at += 1;
                }
                Span::Comment(start, self.at)
            }
            b'/' if self.peek(1) == Some(b'*') => {
                self.block_comment();
                Span::Comment(start, self.at)
            }
            b'\'' => {
                self.at += 1;
                self.quoted(b'\'', false);
                Span::Token(Token::Literal)
            }
            b'e' | b'E' if self.peek(1) == Some(b'\'') => {
                self.opaque_string = true;
                self.at += 2;
                self.quoted(b'\'', true);
                Span::Token(Token::Literal)
            }
            b'"' => {
                self.at += 1;
                let content = self.quoted(b'"', false);
                Span::Token(Token::Quoted(content.replace("\"\"", "\"").to_lowercase()))
            }
            b'$' => {
                self.dollar();
                Span::Token(Token::Literal)
            }
            byte if byte.is_ascii_digit() => {
                while self
                    .peek(0)
                    .is_some_and(|byte| byte.is_ascii_alphanumeric() || byte == b'.')
                {
                    self.at += 1;
                }
                Span::Token(Token::Literal)
            }
            byte if byte == b'_' || byte.is_ascii_alphabetic() || byte >= 0x80 => {
                while self.peek(0).is_some_and(|byte| {
                    byte == b'_' || byte == b'$' || byte.is_ascii_alphanumeric() || byte >= 0x80
                }) {
                    self.at += 1;
                }
                Span::Token(Token::Word(self.sql[start..self.at].to_lowercase()))
            }
            _ => {
                let character = self.sql[start..].chars().next()?;
                self.at += character.len_utf8();
                Span::Token(Token::Punct(character))
            }
        };
        Some(span)
    }

    /// Skip a nested `/* */` comment starting at the cursor.
    fn block_comment(&mut self) {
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
    /// backslash escapes the next byte.
    fn quoted(&mut self, quote: u8, backslashes: bool) -> &'a str {
        let start = self.at;
        while let Some(byte) = self.peek(0) {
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

    /// Skip a parameter (`$1`) or a dollar-quoted body (`$$ … $$`, `$tag$ … $tag$`).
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
        self.opaque_string = true;
        let tag = &self.sql[start..self.at];
        match self.sql[self.at..].find(tag) {
            Some(end) => self.at += end + tag.len(),
            None => self.at = self.bytes.len(),
        }
    }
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
}
