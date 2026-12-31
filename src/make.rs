//! `make:tenant-migration`: write a new tenant migration.

use std::io::Write as _;

use laravel::console::{Console, clap, command};
use laravel::str::Str as _;

/// Where tenant migrations are written, under the application's base path.
const DIRECTORY: &str = "database/tenant_migrations";

/// Write a tenant migration to `database/tenant_migrations`, as the framework's `make:migration`
/// does for a central one.
///
/// The table is taken from the name when neither `--create` nor `--table` is given:
/// `create_projects_table` creates `projects`, and `add_status_to_projects_table` changes it.
///
/// Tenant migrations are registered by name, so the command also prints the lines to add to the
/// application's [`TenantMigrations`](crate::migrations::TenantMigrations). It never edits the
/// application's code, and never overwrites a file.
#[derive(Debug, clap::Parser)]
#[command(name = "make:tenant-migration")]
pub struct MakeTenantMigration {
    /// What the migration does, such as `create_projects_table`.
    name: String,
    /// The table to create.
    #[arg(long, value_name = "TABLE", conflicts_with = "table")]
    create: Option<String>,
    /// The table to change.
    #[arg(long, value_name = "TABLE")]
    table: Option<String>,
}

#[command]
impl MakeTenantMigration {
    #[allow(
        clippy::unused_async,
        clippy::unused_async_trait_impl,
        reason = "a command's `handle` is async"
    )]
    async fn handle(self, console: &mut Console) -> laravel::Result<u8> {
        let name = self.name.snake();
        if name.is_empty()
            || !name
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
        {
            console.error(format!(
                "The migration name `{}` can only have letters, digits and underscores.",
                self.name
            ));
            return Ok(1);
        }

        let stub = match (self.create, self.table) {
            (Some(table), _) => Stub::Create(table),
            (None, Some(table)) => Stub::Alter(table),
            (None, None) => Stub::guess(&name),
        };
        let stem = format!("{}_{name}", laravel::now().strftime("%Y_%m_%d_%H%M%S"));
        let path = format!("{DIRECTORY}/{stem}.rs");
        let base = laravel::config().app.base_path.clone();
        let written = std::fs::create_dir_all(base.join(DIRECTORY)).and_then(|()| {
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(base.join(&path))?
                .write_all(stub.contents().as_bytes())
        });
        if let Err(error) = written {
            console.error(format!("Failed to write `{path}`: {error}"));
            return Ok(1);
        }

        console.success(format!("Tenant migration created at `{path}`."));
        // A module can't start with a digit, and two migrations may share a name.
        let module = format!("m{stem}");
        console.line("Register it with your `TenantMigrations`:");
        console.line("");
        console.line(format!("#[path = \"../{path}\"]"));
        console.line(format!("mod {module};"));
        console.line("");
        console.line(format!(
            ".add(\"{stem}\", laravel_rust_tenancy::tenant_migration!({module}::migrate))"
        ));
        Ok(0)
    }
}

/// What the migration starts as.
#[derive(Debug, PartialEq, Eq)]
enum Stub {
    Create(String),
    Alter(String),
    Blank,
}

impl Stub {
    /// The table a snake-case name says it creates or changes.
    fn guess(name: &str) -> Self {
        let table = |rest: &str| {
            let table = rest.strip_suffix("_table").unwrap_or(rest);
            (!table.is_empty()).then(|| table.to_owned())
        };
        if let Some(table) = name.strip_prefix("create_").and_then(table) {
            return Self::Create(table);
        }
        // The last of them: `add_link_to_page_to_posts_table` changes `posts`.
        ["_to_", "_from_", "_in_"]
            .iter()
            .filter_map(|word| name.rfind(word).map(|at| (at, at + word.len())))
            .filter(|(at, _)| *at > 0)
            .max()
            .and_then(|(_, end)| table(&name[end..]))
            .map_or(Self::Blank, Self::Alter)
    }

    fn contents(&self) -> String {
        let (parameter, body) = match self {
            Self::Create(table) => (
                "tx",
                format!(
                    "    tx.schema()
        .create({table:?}, |table| {{
            table.id();
            table.timestamps();
        }})
        .await"
                ),
            ),
            Self::Alter(table) => (
                "tx",
                format!("    tx.schema().alter({table:?}, |_table| {{}}).await"),
            ),
            Self::Blank => ("_tx", "    Ok(())".to_owned()),
        };
        format!(
            "use laravel::db::Transaction;

pub async fn migrate({parameter}: &mut Transaction<'_>) -> laravel::Result<()> {{
{body}
}}
"
        )
    }
}

#[cfg(test)]
mod tests {
    use super::Stub;

    #[test]
    fn the_table_is_read_from_the_name() {
        let create = |table: &str| Stub::Create(table.into());
        let alter = |table: &str| Stub::Alter(table.into());
        for (name, expected) in [
            ("create_projects_table", create("projects")),
            ("create_projects", create("projects")),
            ("add_status_to_projects_table", alter("projects")),
            ("add_link_to_page_to_posts_table", alter("posts")),
            ("drop_status_from_projects", alter("projects")),
            ("create_", Stub::Blank),
            ("backfill_totals", Stub::Blank),
        ] {
            assert_eq!(Stub::guess(name), expected, "{name}");
        }
    }
}
