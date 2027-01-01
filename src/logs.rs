//! A log file for each tenant.
//!
//! Every tenant scope already carries its tenant in a span, so each line of the shared log names
//! it. [`TenantLogFiles`] also writes what happens inside a tenant's scope to files of the
//! tenant's own, one a day:
//!
//! ```no_run
//! use laravel_rust_tenancy::logs::TenantLogFiles;
//!
//! laravel::Application::configure().with_logging(|logging, config| {
//!     let directory = config.app.base_path.join("storage/logs/tenants");
//!     // storage/logs/tenants/acme/laravel.2027-01-31.log
//!     logging.layer(TenantLogFiles::new(directory).days(14));
//! });
//! ```
//!
//! Lines logged outside every tenant's scope aren't written to any of these files. The configured
//! channels still get every line.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::fs::{File, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, PoisonError};

use laravel::time::Timestamp;
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id};
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::layer::{Context, Layer};
use tracing_subscriber::registry::LookupSpan;

use crate::TenantKey;

/// How many tenants' files stay open at once.
const OPEN_FILES: usize = 64;

/// A log layer that writes each tenant's lines to the tenant's own files: see [the module](self).
/// It writes `INFO` and above, unless [`level`](Self::level) says otherwise.
///
/// A line is written before the code that logged it goes on, so none is lost when the process
/// ends. A line that can't be written is dropped, and the first one is reported on stderr.
#[derive(Debug)]
pub struct TenantLogFiles {
    directory: PathBuf,
    level: Level,
    days: Option<usize>,
    /// Each tenant's open file, and the day it's for.
    open: Mutex<HashMap<TenantKey, (String, File)>>,
    failed: AtomicBool,
}

impl TenantLogFiles {
    /// Keep each tenant's files in a directory of its own in `directory`, which is made when it's
    /// first needed.
    #[must_use]
    pub fn new(directory: impl Into<PathBuf>) -> Self {
        Self {
            directory: directory.into(),
            level: Level::INFO,
            days: None,
            open: Mutex::default(),
            failed: AtomicBool::new(false),
        }
    }

    /// Write lines of `level` and above.
    #[must_use]
    pub const fn level(mut self, level: Level) -> Self {
        self.level = level;
        self
    }

    /// Keep each tenant's newest `days` files, and delete older ones when the tenant's next file is
    /// started. Without it, every file is kept.
    #[must_use]
    pub const fn days(mut self, days: usize) -> Self {
        self.days = Some(days);
        self
    }

    fn write(&self, tenant: &TenantKey, day: &str, line: &str) -> std::io::Result<()> {
        let mut open = self.open.lock().unwrap_or_else(PoisonError::into_inner);
        if open.get(tenant).is_none_or(|(opened, _)| opened != day) {
            let directory = self.directory.join(tenant.as_str());
            std::fs::create_dir_all(&directory)?;
            let file = OpenOptions::new()
                .create(true)
                .append(true)
                .open(directory.join(format!("laravel.{day}.log")))?;
            if let Some(days) = self.days {
                prune(&directory, days.max(1))?;
            }
            if open.len() >= OPEN_FILES {
                open.clear();
            }
            open.insert(tenant.clone(), (day.to_owned(), file));
        }
        let Some((_, file)) = open.get_mut(tenant) else {
            return Ok(());
        };
        // One write, so that processes sharing the file don't mix their lines.
        file.write_all(line.as_bytes())
    }
}

/// Delete all but the newest `keep` of the log files in `directory`. Other files are left alone.
fn prune(directory: &Path, keep: usize) -> std::io::Result<()> {
    let mut files = Vec::new();
    for entry in std::fs::read_dir(directory)? {
        let name = entry?.file_name();
        if let Some(name) = name.to_str()
            && let Some(day) = name
                .strip_prefix("laravel.")
                .and_then(|rest| rest.strip_suffix(".log"))
            && day.len() == 10
            && day.bytes().all(|b| b.is_ascii_digit() || b == b'-')
        {
            files.push(name.to_owned());
        }
    }
    files.sort_unstable();
    let old = files.len().saturating_sub(keep);
    for name in &files[..old] {
        match std::fs::remove_file(directory.join(name)) {
            // Another process pruned it first.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            result => result?,
        }
    }
    Ok(())
}

/// The tenant a span was opened for.
struct SpanTenant(TenantKey);

#[derive(Default)]
struct TenantField(Option<String>);

impl Visit for TenantField {
    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "tenant" {
            self.0 = Some(value.to_owned());
        }
    }

    fn record_debug(&mut self, _field: &Field, _value: &dyn std::fmt::Debug) {}
}

/// An event's message, and its other fields as ` name=value`.
#[derive(Default)]
struct Line {
    message: String,
    fields: String,
}

impl Visit for Line {
    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            value.clone_into(&mut self.message);
        } else {
            let _ = write!(self.fields, " {}={value:?}", field.name());
        }
    }

    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.message = format!("{value:?}");
        } else {
            let _ = write!(self.fields, " {}={value:?}", field.name());
        }
    }
}

/// `text` with its control characters escaped. A line after the first is indented, so that text a
/// user wrote can't pass for a line of the log.
fn one_entry(text: &str) -> String {
    let mut entry = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '\n' => entry.push_str("\n    "),
            '\t' => entry.push('\t'),
            control if control.is_control() => entry.extend(control.escape_default()),
            other => entry.push(other),
        }
    }
    entry
}

impl<S> Layer<S> for TenantLogFiles
where
    S: Subscriber + for<'span> LookupSpan<'span>,
{
    fn on_new_span(&self, attributes: &Attributes<'_>, id: &Id, context: Context<'_, S>) {
        let metadata = attributes.metadata();
        if metadata.name() != "tenant" || metadata.target() != "laravel_rust_tenancy" {
            return;
        }
        let mut field = TenantField::default();
        attributes.record(&mut field);
        // Parsed again, as it names a directory.
        let tenant = field.0.and_then(|key| TenantKey::parse(key).ok());
        if let (Some(tenant), Some(span)) = (tenant, context.span(id)) {
            span.extensions_mut().replace(SpanTenant(tenant));
        }
    }

    fn on_event(&self, event: &Event<'_>, context: Context<'_, S>) {
        let metadata = event.metadata();
        if *metadata.level() > self.level {
            return;
        }
        // The nearest tenant's.
        let tenant = context.event_scope(event).and_then(|mut scope| {
            scope.find_map(|span| {
                let extensions = span.extensions();
                extensions
                    .get::<SpanTenant>()
                    .map(|tenant| tenant.0.clone())
            })
        });
        let Some(tenant) = tenant else {
            return;
        };
        let mut line = Line::default();
        event.record(&mut line);
        let now = Timestamp::now().to_string();
        let day = now.get(..10).unwrap_or(&now);
        let text = format!(
            "{now} {:>5} {}: {}\n",
            metadata.level(),
            metadata.target(),
            one_entry(&format!("{}{}", line.message, line.fields)),
        );
        if let Err(error) = self.write(&tenant, day, &text)
            && !self.failed.swap(true, Ordering::Relaxed)
        {
            let _ = writeln!(
                std::io::stderr(),
                "a tenant's log file in `{}` can't be written: {error}",
                self.directory.display()
            );
        }
    }

    fn max_level_hint(&self) -> Option<tracing::level_filters::LevelFilter> {
        Some(self.level.into())
    }
}
