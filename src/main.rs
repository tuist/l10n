mod cache;
mod checkpoint;
mod config;
mod document;
mod git;
mod github_app;
mod locks;
mod pipeline;
mod provider;
mod recovery;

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
    /// Restore generated changes from an open translation pull request
    Recover {
        /// Automation branch (defaults to L10N_BRANCH or l10n/translations)
        #[arg(long)]
        branch: Option<String>,
    },
    /// Restore or publish durable translation checkpoints on a Git branch
    Checkpoint {
        #[arg(long, global = true)]
        branch: Option<String>,
        #[command(subcommand)]
        action: CheckpointAction,
    },
    /// Run git with l10n's GitHub credentials: a fresh App installation token
    /// when L10N_GITHUB_APP_CLIENT_ID and L10N_GITHUB_APP_PRIVATE_KEY are set
    Git {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, required = true)]
        args: Vec<String>,
    },
    /// Print a fresh GitHub App installation token for a push l10n does not
    /// make itself, such as the pull request branch
    AppToken,
    /// Translate changed content (publishes checkpoints only when explicitly configured)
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
        #[arg(long, conflicts_with = "checkpoint_branch")]
        checkpoint: Option<PathBuf>,
        /// Persist validated files to this automation branch's checkpoint branch
        #[arg(long)]
        checkpoint_branch: Option<String>,
    },
}

#[derive(Subcommand)]
enum CheckpointAction {
    /// Restore validated translation memory from the checkpoint branch
    Restore,
    /// Publish a validated file checkpoint supplied as JSON on stdin
    Publish,
}

fn automation_branch(branch: Option<String>) -> String {
    branch
        .or_else(|| std::env::var("L10N_BRANCH").ok())
        .unwrap_or_else(|| "l10n/translations".into())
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
        Command::Recover { branch } => recovery::recover(&root, &automation_branch(branch))?,
        Command::Checkpoint { branch, action } => {
            let base = automation_branch(branch);
            match action {
                CheckpointAction::Restore => checkpoint::restore(&root, &base)?,
                CheckpointAction::Publish => {
                    let branch = checkpoint::branch(&root, &base)?;
                    let record = serde_json::from_reader(std::io::stdin().lock())?;
                    checkpoint::publish(&root, &branch, &record)?;
                }
            }
        }
        Command::Git { args } => {
            let status = git::command(&root)?.args(&args).status()?;
            std::process::exit(status.code().unwrap_or(1));
        }
        Command::AppToken => println!("{}", github_app::app_token()?),
        Command::Translate {
            locale,
            cache,
            jobs,
            checkpoint,
            checkpoint_branch,
        } => {
            let checkpoint_branch = checkpoint_branch
                .map(|branch| checkpoint::branch(&root, &branch))
                .transpose()?;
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
                checkpoint_branch.as_deref(),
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
