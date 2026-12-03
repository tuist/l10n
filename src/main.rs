mod cache;
mod config;
mod document;
mod locks;
mod pipeline;
mod provider;

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use std::{fs, path::PathBuf};

#[derive(Parser)]
#[command(name = "l10n", version = option_env!("L10N_VERSION").unwrap_or(env!("CARGO_PKG_VERSION")), about)]
struct Cli {
    /// Repository directory
    #[arg(short = 'C', long, default_value = ".", global = true)]
    directory: PathBuf,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Create a starter L10N.md without overwriting an existing one
    Init,
    /// Show source files, locales, and output paths without calling a provider
    Plan {
        #[arg(long)]
        locale: Option<String>,
    },
    /// Translate changed content (does not commit, push, or open a PR)
    Translate {
        #[arg(long)]
        locale: Option<String>,
        /// Use Struo's configured cache, including Tuist, for translation memory
        #[arg(long)]
        cache: bool,
        /// Maximum number of files translated concurrently
        #[arg(long, default_value = "1")]
        jobs: std::num::NonZeroUsize,
        /// Run this program with each validated file checkpoint as JSON on stdin
        #[arg(long)]
        checkpoint: Option<PathBuf>,
    },
}

fn run() -> Result<()> {
    let cli = Cli::parse();
    let root = cli
        .directory
        .canonicalize()
        .context("repository directory does not exist")?;
    match cli.command {
        Command::Init => {
            let path = root.join("L10N.md");
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
                .context("cannot create L10N.md (it may already exist)")?;
            use std::io::Write;
            file.write_all(b"---\nsource_language: en\nmodel: gpt-4.1\nsources:\n  \"docs/**/*.md\": \"i18n/{locale}/{relpath}\"\ntargets: [de, es]\nfrontmatter: preserve\n---\n\nDescribe your product, audience, and terminology here.\n")?;
            println!("Created L10N.md");
        }
        Command::Plan { locale } => {
            let plan = config::plan(&root, locale.as_deref())?;
            println!("{}", serde_json::to_string_pretty(&plan)?);
        }
        Command::Translate {
            locale,
            cache,
            jobs,
            checkpoint,
        } => {
            let plan = config::plan(&root, locale.as_deref())?;
            if plan.is_empty() && locks::all(&root)?.is_empty() {
                bail!("no translation sources matched; check L10N.md and --locale");
            }
            let summary = pipeline::translate(
                &root,
                &plan,
                cache,
                locale.as_deref(),
                checkpoint.as_deref(),
                jobs.get(),
            )?;
            println!("{}", serde_json::to_string_pretty(&summary)?);
        }
    }
    Ok(())
}

fn main() {
    if let Err(error) = run() {
        eprintln!("error: {error:#}");
        std::process::exit(1);
    }
}
