//! A small, conservative reader for the SQL that query guards see.
//!
//! The guards see the statement's text but not its bound values. These helpers normalise the
//! text and find the tables a statement names. They only need to recognise what the query
//! builder and ordinary hand-written SQL produce. Anything they can't read must be treated as
//! unknown by the caller, never as safe.

/// The statement in lower case, with every run of whitespace collapsed to one space.
pub(crate) fn normalise(sql: &str) -> String {
    let mut normalised = String::with_capacity(sql.len());
    for word in sql.split_whitespace() {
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

/// The tables a normalised statement names after `from`, `join`, `into`, `update` and `table`
/// (as in `truncate table`), plus the first word after `truncate`.
pub(crate) fn referenced_tables(normalised: &str) -> Vec<String> {
    let tokens: Vec<&str> = normalised
        .split([' ', ',', '(', ')', ';'])
        .filter(|token| !token.is_empty())
        .collect();

    let mut tables = Vec::new();
    // Every name in a `truncate` counts, as in `truncate a, b`.
    if tokens.first() == Some(&"truncate") {
        let options = [
            "truncate", "table", "only", "restart", "continue", "identity", "cascade", "restrict",
        ];
        tables.extend(
            tokens
                .iter()
                .filter(|token| !options.contains(token))
                .map(|token| bare_identifier(token)),
        );
    }
    for pair in tokens.windows(2) {
        let [keyword, name] = pair else { continue };
        let names_a_table = matches!(
            *keyword,
            "from" | "join" | "into" | "update" | "table" | "truncate"
        );
        let is_keyword = matches!(*name, "select" | "table" | "only" | "lateral" | "if");
        if names_a_table && !is_keyword {
            tables.push(bare_identifier(name));
        }
    }
    // `truncate only x` and `truncate table only x`.
    for triple in tokens.windows(3) {
        if matches!(triple[0], "truncate" | "table") && triple[1] == "only" {
            tables.push(bare_identifier(triple[2]));
        }
    }
    tables.sort();
    tables.dedup();
    tables
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tables(sql: &str) -> Vec<String> {
        referenced_tables(&normalise(sql))
    }

    #[test]
    fn normalise_collapses_whitespace_and_case() {
        assert_eq!(
            normalise("UPDATE  posts\n\tSET x = 1\nWHERE y"),
            "update posts set x = 1 where y"
        );
    }

    #[test]
    fn finds_tables_in_builder_and_raw_sql() {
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
}
