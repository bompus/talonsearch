//! The command line of the programs that follow a database.

use crate::{
    db_env, default_cdc_threads, env_value, open_mapping_file, ParsedDbUrl, SslMode, TableEngines,
};
use std::io;
use std::path::PathBuf;
use std::process::exit;

/// The arguments, read one at a time as `--flag value` or `--flag=value`. A value that is missing or
/// malformed ends the program with status 2.
#[derive(Debug)]
pub struct Flags {
    args: std::vec::IntoIter<String>,
    flag: String,
    inline: Option<String>,
}

impl Flags {
    /// `args` starts after the program's name.
    pub fn new(args: Vec<String>) -> Self {
        Self { args: args.into_iter(), flag: String::new(), inline: None }
    }

    /// Moves to the next flag and returns its name.
    pub fn next_flag(&mut self) -> Option<String> {
        let arg = self.args.next()?;
        (self.flag, self.inline) = match arg.split_once('=') {
            Some((flag, value)) => (flag.to_owned(), Some(value.to_owned())),
            None => (arg, None),
        };
        Some(self.flag.clone())
    }

    /// The current flag's value.
    pub fn value(&mut self) -> String {
        self.inline.take().or_else(|| self.args.next()).unwrap_or_else(|| {
            talonsearch_core::log!("missing value for {}", self.flag);
            exit(2);
        })
    }

    /// The current flag's value as a number.
    pub fn number<T: std::str::FromStr>(&mut self) -> T {
        let v = self.value();
        v.parse().unwrap_or_else(|_| {
            talonsearch_core::log!("invalid {}: {v}", self.flag);
            exit(2);
        })
    }

    /// Whether the current flag, which may have `=true`, `=false`, `=1` or `=0`, is on.
    pub fn is_on(&self) -> bool {
        match self.inline.as_deref().map(str::to_ascii_lowercase).as_deref() {
            None | Some("true" | "1") => true,
            Some("false" | "0") => false,
            Some(other) => {
                talonsearch_core::log!("invalid boolean value for {}: {other}", self.flag);
                exit(2);
            }
        }
    }
}

/// What differs between the programs.
#[derive(Debug, Clone, Copy)]
pub struct Program {
    pub name: &'static str,
    /// Printed for `--help`, after the name and the version.
    pub help: &'static str,
    pub parse_url: fn(&str) -> io::Result<ParsedDbUrl>,
    /// The environment variables with a URL and with the parts in the order of `db_env`.
    pub url_var: &'static str,
    pub part_vars: [&'static str; 6],
    pub root_cert_var: Option<&'static str>,
    /// The name of the file with the saved position, in the index directory.
    pub checkpoint: &'static str,
}

impl Program {
    /// Ends the program with status 2.
    pub fn refuse(&self, why: &str) -> ! {
        talonsearch_core::log!("{why}\nRun `{} --help` for usage.", self.name);
        exit(2);
    }
}

/// The options that every program has.
#[derive(Debug)]
pub struct Args {
    pub conn: ParsedDbUrl,
    pub backfill: bool,
    pub reconnect_max_ms: u64,
    pub max_reconnects: Option<u32>,
    pub compact_every: Option<u64>,
    pub threads: usize,
    pub max_commits: Option<u64>,
    pub print_ready: bool,
    index_dir: PathBuf,
    mapping: PathBuf,
    schema: Option<PathBuf>,
    checkpoint: Option<PathBuf>,
}

impl Args {
    /// Reads the command line and the environment. `own` takes the options that only this program has,
    /// and returns `false` for others.
    pub fn read(
        program: &Program,
        mut own: impl FnMut(&str, &mut Flags) -> bool,
    ) -> io::Result<Self> {
        let mut args = Self {
            conn: ParsedDbUrl::default(),
            backfill: false,
            reconnect_max_ms: 30_000,
            max_reconnects: None,
            compact_every: None,
            threads: default_cdc_threads(),
            max_commits: None,
            print_ready: false,
            index_dir: PathBuf::new(),
            mapping: PathBuf::new(),
            schema: None,
            checkpoint: None,
        };
        let conn = &mut args.conn;
        let mut flags = Flags::new(std::env::args().skip(1).collect());
        while let Some(flag) = flags.next_flag() {
            match flag.as_str() {
                "--url" => {
                    *conn = (program.parse_url)(&flags.value())?.or(std::mem::take(conn));
                }
                "--host" => conn.host = Some(flags.value()),
                "--port" => conn.port = Some(flags.number()),
                "--user" => conn.user = Some(flags.value()),
                "--password" => conn.password = Some(flags.value()),
                "--database" => conn.database = Some(flags.value()),
                "--sslmode" => conn.ssl_mode = Some(SslMode::parse(&flags.value())?),
                "--sslrootcert" => conn.ssl_root_cert = Some(PathBuf::from(flags.value())),
                "--backfill" => args.backfill = flags.is_on(),
                "--reconnect-max-ms" => args.reconnect_max_ms = flags.number(),
                "--max-reconnects" => args.max_reconnects = Some(flags.number()),
                "--compact-every" => args.compact_every = Some(flags.number()),
                "--threads" => args.threads = flags.number::<usize>().max(1),
                "--index-dir" => args.index_dir = PathBuf::from(flags.value()),
                "--mapping" => args.mapping = PathBuf::from(flags.value()),
                "--schema" => args.schema = Some(PathBuf::from(flags.value())),
                "--checkpoint" => args.checkpoint = Some(PathBuf::from(flags.value())),
                "--max-commits" => args.max_commits = Some(flags.number()),
                "--print-ready" => args.print_ready = flags.is_on(),
                "--version" | "-V" => {
                    let (version, sha) = (talonsearch_core::VERSION, talonsearch_core::GIT_SHA);
                    println!("{} {version} ({sha})", program.name);
                    exit(0);
                }
                "--help" | "-h" => {
                    println!("{} {} {}", program.name, talonsearch_core::VERSION, program.help);
                    exit(0);
                }
                other if own(other, &mut flags) => {}
                other => program.refuse(&format!("unknown argument: {other}")),
            }
        }
        if args.index_dir.as_os_str().is_empty() || args.mapping.as_os_str().is_empty() {
            program.refuse("--index-dir and --mapping are required");
        }
        // After the flags, so that a broken variable never blocks --help. Flags win over the variables
        // for the parts, and those over the one with a URL.
        let mut parts = db_env(program.part_vars)?;
        parts.ssl_root_cert = program.root_cert_var.and_then(env_value).map(PathBuf::from);
        args.conn = args.conn.or(parts);
        if let Some(url) = env_value(program.url_var) {
            args.conn = args.conn.or((program.parse_url)(&url)?);
        }
        Ok(args)
    }

    /// Opens the indexes of the mapping file, and says where the position is saved.
    pub fn open(&self, program: &Program) -> io::Result<(TableEngines, PathBuf)> {
        let schema = self.schema.as_deref();
        let tables = open_mapping_file(program.name, &self.index_dir, &self.mapping, schema)?;
        let checkpoint = self.checkpoint.clone();
        Ok((tables, checkpoint.unwrap_or_else(|| self.index_dir.join(program.checkpoint))))
    }
}
