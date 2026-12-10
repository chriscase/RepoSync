//! RepoSync command-line management tool.
//!
//! Provides subcommands for inspecting sync status, managing conflicts,
//! editing identity mappings, viewing the audit log, and generating /
//! validating configuration files.
//!
//! Also provides the `personal` subcommand group for Personal Branch Mode.

mod conflict_decision;
mod personal;
mod status;
mod svn_hook;
mod svn_recovery;
mod svn_recovery_args;
mod svn_site_recovery;
mod sync_now_guard;
mod upgrade_preflight;

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use tracing_subscriber::EnvFilter;

use reposync_core::config::AppConfig;
use reposync_core::db::Database;
use reposync_core::identity::IdentityMapper;

// ---------------------------------------------------------------------------
// CLI argument definitions
// ---------------------------------------------------------------------------

/// RepoSync command-line management tool.
#[derive(Parser, Debug)]
#[command(
    name = "reposync",
    version,
    about = "Manage and inspect a RepoSync synchronization bridge"
)]
struct Cli {
    /// Path to the TOML configuration file.
    #[arg(
        short,
        long,
        global = true,
        default_value = "/etc/reposync/config.toml"
    )]
    config: PathBuf,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Show current synchronization status.
    Status,

    /// Inspect a quiesced pre-upgrade Team database for missing historical SVN identity.
    UpgradePreflight {
        /// Checkpointed standalone snapshot of the legacy reposync.db.
        #[arg(long)]
        database: PathBuf,
    },

    /// Rehearse or record SVN continuity for a stopped legacy Team installation.
    RecoverSvnLineage {
        #[command(subcommand)]
        action: svn_recovery_args::RecoveryAction,
    },

    /// Install or remove the SVN post-commit notification (run on the SVN server).
    SvnHook {
        #[command(subcommand)]
        action: svn_hook::SvnHookAction,
    },

    /// Manage sync conflicts.
    Conflicts {
        #[command(subcommand)]
        action: ConflictsAction,
    },

    /// Trigger an immediate sync cycle.
    Sync {
        #[command(subcommand)]
        action: SyncAction,
    },

    /// Manage SVN-to-Git identity mappings.
    Identity {
        #[command(subcommand)]
        action: IdentityAction,
    },

    /// Generate a default configuration file.
    Init {
        /// Output path for the generated config file.
        #[arg(short, long, default_value = "./reposync.toml")]
        output: PathBuf,
    },

    /// Validate a configuration file.
    Validate,

    /// Show recent audit log entries.
    Audit {
        /// Maximum number of entries to show.
        #[arg(short, long, default_value = "20")]
        limit: u32,
    },

    /// Personal Branch Mode — individual SVN↔Git sync.
    Personal {
        /// Path to the personal config file.
        #[arg(long, default_value = "~/.config/reposync/personal.toml")]
        personal_config: String,

        #[command(subcommand)]
        action: personal::PersonalCommands,
    },
}

#[derive(Subcommand, Debug)]
enum ConflictsAction {
    /// List all active conflicts.
    List {
        /// Filter by status: detected, resolved, deferred.
        #[arg(short, long)]
        status: Option<String>,

        /// Number of results.
        #[arg(long, default_value = "20")]
        limit: u32,
    },
    /// Show details of a specific conflict.
    Show {
        /// Conflict ID.
        id: String,
    },
    /// Resolve a conflict.
    Resolve {
        /// Conflict ID.
        id: String,

        /// Take one side as it is: svn or git.
        #[arg(long, required_unless_present = "content_file")]
        accept: Option<String>,

        /// Record a manual edit: a UTF-8 text file holding the resolved content.
        #[arg(long, value_name = "PATH", conflicts_with = "accept")]
        content_file: Option<std::path::PathBuf>,
    },
}

#[derive(Subcommand, Debug)]
enum SyncAction {
    /// Run one sync cycle for the configuration file's pair. Refused once the
    /// service has registered a pair; use Sync Now in the service instead.
    Now,
}

#[derive(Subcommand, Debug)]
enum IdentityAction {
    /// Test mapping an SVN user to a Git identity.
    Lookup {
        /// SVN username to look up.
        svn_user: String,
    },
}

// ---------------------------------------------------------------------------
// Main
// ---------------------------------------------------------------------------

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    let logging = tracing_subscriber::fmt().with_target(false).without_time();
    if matches!(cli.command, Commands::RecoverSvnLineage { .. }) {
        // Long historical tree checks have numeric progress messages. Keep
        // those on stderr so the reviewed evidence remains usable on stdout.
        logging
            .with_env_filter(EnvFilter::new(
                "warn,reposync_core::legacy_svn_recovery=info,reposync_core::legacy_site_recovery=info",
            ))
            .with_writer(std::io::stderr)
            .init();
    } else {
        logging.with_env_filter(EnvFilter::new("warn")).init();
    }

    match run(cli).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("Error: {:#}", e);
            ExitCode::FAILURE
        }
    }
}

async fn run(cli: Cli) -> Result<()> {
    match cli.command {
        Commands::Init { output } => cmd_init(&output),
        Commands::UpgradePreflight { database } => upgrade_preflight::run(&database),
        Commands::RecoverSvnLineage { action } => svn_recovery::run(action).await,
        Commands::Validate => cmd_validate(&cli.config),
        Commands::SvnHook { action } => svn_hook::run(action),
        Commands::Personal {
            personal_config,
            action,
        } => personal::run_personal(action, &personal_config).await,
        Commands::Identity { action } => {
            let config = load_config(&cli.config)?;
            cmd_identity(&config, action)
        }
        _ => {
            // All other commands need the team-mode config and database
            let writer = matches!(
                &cli.command,
                Commands::Sync { .. }
                    | Commands::Conflicts {
                        action: ConflictsAction::Resolve { .. }
                    }
            );
            let config = load_config_for(&cli.config, writer)?;
            let db = open_database(&config, writer)?;

            match cli.command {
                Commands::Status => cmd_status(&db),
                Commands::Conflicts { action } => {
                    cmd_conflicts(&db, action, config.sync.apply_conflict_decisions)
                }
                Commands::Sync { action } => cmd_sync(db, &config, action).await,
                Commands::Audit { limit } => cmd_audit(&db, limit),
                _ => unreachable!(),
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Config helpers
// ---------------------------------------------------------------------------

fn load_config(path: &PathBuf) -> Result<AppConfig> {
    let mut config =
        AppConfig::load_from_file(path).context("failed to load configuration file")?;
    config
        .resolve_env_vars()
        .context("failed to resolve environment variables")?;
    Ok(config)
}

/// Writer commands (`sync`, `conflicts resolve`) fetch and push
/// `github.default_branch`, so they refuse one Git cannot use. Read-only
/// commands still load such a file so an operator can investigate.
fn load_config_for(path: &PathBuf, writer: bool) -> Result<AppConfig> {
    let config = load_config(path)?;
    if writer {
        config
            .validate_default_branch()
            .context("configuration validation failed")?;
    }
    Ok(config)
}

fn open_database(config: &AppConfig, writer: bool) -> Result<Database> {
    if writer {
        Database::open_cli_writer(&config.daemon.data_dir)
            .context("CLI startup writer admission refused")
    } else {
        Database::open_existing_read_only(config.daemon.data_dir.join("reposync.db"))
            .context("failed to open existing database for inspection")
    }
}

// ---------------------------------------------------------------------------
// Subcommand implementations
// ---------------------------------------------------------------------------

fn cmd_init(output: &PathBuf) -> Result<()> {
    let default_config = r#"# RepoSync Configuration
# See documentation for all available options.

[daemon]
poll_interval_secs = 60
log_level = "info"
data_dir = "/var/lib/reposync"

[svn]
url = "https://svn.example.com/repo"
username = "svn_user"
password_env = "SVN_PASSWORD"
layout = "standard"
trunk_path = "trunk"
branches_path = "branches"
tags_path = "tags"
# webhook_secret_env = "SVN_WEBHOOK_SECRET"

[github]
api_url = "https://api.github.com"
repo = "owner/repo"
token_env = "GITHUB_TOKEN"
webhook_secret_env = "GITHUB_WEBHOOK_SECRET"
default_branch = "main"

[identity]
email_domain = "example.com"

[web]
listen = "127.0.0.1:3000"
auth_mode = "simple"
admin_password_env = "REPOSYNC_ADMIN_PASSWORD"

[notifications]
# slack_webhook_url_env = "SLACK_WEBHOOK_URL"
# email_smtp = "smtp.example.com:587"
# email_from = "reposync@example.com"
# email_recipients = ["admin@example.com"]

[sync]
mode = "direct"
auto_merge = true
sync_tags = true
"#;

    if output.exists() {
        anyhow::bail!(
            "file already exists: {}. Use a different path or remove the existing file.",
            output.display()
        );
    }

    std::fs::write(output, default_config).context("failed to write config file")?;

    println!("Default configuration written to {}", output.display());
    println!();
    println!("Next steps:");
    println!("  1. Edit the config file with your SVN and GitHub details");
    println!("  2. Set the referenced environment variables (SVN_PASSWORD, GITHUB_TOKEN, etc.)");
    println!(
        "  3. Validate with: reposync validate --config {}",
        output.display()
    );
    println!(
        "  4. Start the daemon: reposync-daemon --config {}",
        output.display()
    );

    Ok(())
}

fn cmd_validate(config_path: &PathBuf) -> Result<()> {
    println!("Validating configuration: {}", config_path.display());
    println!();

    let config = AppConfig::load_from_file(config_path).context("failed to parse configuration")?;

    // Check structure
    println!("  [OK] TOML structure is valid");

    // Resolve env vars (non-fatal warnings)
    let mut config = config;
    let _ = config.resolve_env_vars();
    println!("  [OK] Environment variable references processed");

    // Validate values
    match config.validate() {
        Ok(()) => {
            println!("  [OK] All required fields are valid");
        }
        Err(e) => {
            println!("  [FAIL] Validation error: {}", e);
            anyhow::bail!("configuration validation failed");
        }
    }

    // Summary
    println!();
    println!("Configuration summary:");
    println!("  SVN URL       : {}", config.svn.url);
    println!("  SVN user      : {}", config.svn.username);
    println!(
        "  SVN password  : {}",
        if config.svn.password.is_some() {
            "set"
        } else {
            "NOT SET"
        }
    );
    println!("  GitHub repo   : {}", config.github.repo);
    println!(
        "  GitHub token  : {}",
        if config.github.token.is_some() {
            "set"
        } else {
            "NOT SET"
        }
    );
    println!(
        "  Webhook secret: {}",
        if config.github.webhook_secret.is_some() {
            "set"
        } else {
            "not set"
        }
    );
    println!("  Web listen    : {}", config.web.listen);
    println!("  Poll interval : {}s", config.daemon.poll_interval_secs);
    println!("  Data directory: {}", config.daemon.data_dir.display());
    println!();
    println!("Configuration is valid.");

    Ok(())
}

fn cmd_status(db: &Database) -> Result<()> {
    status::write_status_report(db, &mut std::io::stdout())?;
    Ok(())
}

fn cmd_conflicts(db: &Database, action: ConflictsAction, apply_decisions: bool) -> Result<()> {
    match action {
        ConflictsAction::List { status, limit } => {
            let conflicts = db
                .list_conflicts(status.as_deref(), limit)
                .context("failed to list conflicts")?;

            if conflicts.is_empty() {
                println!("No conflicts found.");
                return Ok(());
            }

            println!(
                "{:<38} {:<10} {:<40} {:<10}",
                "ID", "STATUS", "FILE", "SVN REV"
            );
            println!("{}", "-".repeat(100));

            for c in &conflicts {
                let rev = c
                    .svn_rev
                    .map(|r: i64| r.to_string())
                    .unwrap_or_else(|| "-".to_string());
                println!(
                    "{:<38} {:<10} {:<40} {:<10}",
                    c.id,
                    c.status,
                    truncate(&c.file_path, 38),
                    rev,
                );
            }

            println!();
            println!("{} conflict(s) shown", conflicts.len());

            Ok(())
        }

        ConflictsAction::Show { id } => {
            let conflict = db
                .get_conflict(&id)
                .context("database error")?
                .ok_or_else(|| anyhow::anyhow!("conflict '{}' not found", id))?;

            println!("Conflict: {}", conflict.id);
            println!("==========={}", "=".repeat(conflict.id.len()));
            println!();
            println!("  File path    : {}", conflict.file_path);
            println!("  Type         : {}", conflict.conflict_type);
            println!("  Status       : {}", conflict.status);
            println!(
                "  SVN revision : {}",
                conflict
                    .svn_rev
                    .map(|r: i64| r.to_string())
                    .unwrap_or_else(|| "-".to_string())
            );
            println!(
                "  Git hash     : {}",
                conflict.git_sha.as_deref().unwrap_or("-")
            );
            println!("  Created at   : {}", conflict.created_at);

            if let Some(ref resolution) = conflict.resolution {
                println!("  Resolution   : {}", resolution);
                println!(
                    "  Resolved at  : {}",
                    conflict.resolved_at.as_deref().unwrap_or("-")
                );
                println!(
                    "  Resolved by  : {}",
                    conflict.resolved_by.as_deref().unwrap_or("-")
                );
            }

            if conflict.svn_content.is_some() || conflict.git_content.is_some() {
                println!();
                if let Some(ref content) = conflict.svn_content {
                    println!("SVN Content ({} bytes):", content.len());
                    println!("{}", "-".repeat(40));
                    let preview = if content.len() > 1000 {
                        format!(
                            "{}...\n[truncated, {} bytes total]",
                            &content[..1000],
                            content.len()
                        )
                    } else {
                        content.clone()
                    };
                    println!("{}", preview);
                }
                println!();
                if let Some(ref content) = conflict.git_content {
                    println!("Git Content ({} bytes):", content.len());
                    println!("{}", "-".repeat(40));
                    let preview = if content.len() > 1000 {
                        format!(
                            "{}...\n[truncated, {} bytes total]",
                            &content[..1000],
                            content.len()
                        )
                    } else {
                        content.clone()
                    };
                    println!("{}", preview);
                }
            }

            Ok(())
        }

        ConflictsAction::Resolve {
            id,
            accept,
            content_file,
        } => {
            let line = match (accept, content_file) {
                (Some(accept), None) => {
                    conflict_decision::record(db, &id, &accept, apply_decisions)?
                }
                (None, Some(file)) => {
                    conflict_decision::record_manual_edit(db, &id, &file, apply_decisions)?
                }
                // clap refuses both and neither before this point.
                _ => anyhow::bail!("give exactly one of --accept and --content-file"),
            };
            println!("{line}");
            Ok(())
        }
    }
}

async fn cmd_sync(db: Database, config: &AppConfig, action: SyncAction) -> Result<()> {
    match action {
        SyncAction::Now => {
            // Before the engine is built or a checkout is opened.
            if let Some(refusal) = sync_now_guard::refusal(&db)? {
                anyhow::bail!(refusal);
            }
            println!("Triggering immediate sync cycle...");
            println!();

            let svn_client = reposync_core::svn::SvnClient::new(
                &config.svn.url,
                &config.svn.username,
                config.svn.password.as_deref().unwrap_or(""),
            );

            let git_repo_path = config.daemon.data_dir.join("git-repo");
            let git_client = reposync_core::git::GitClient::new(&git_repo_path)
                .context("failed to open Git repository")?;

            let identity = IdentityMapper::new(&config.identity)
                .context("failed to initialize identity mapper")?;

            let engine = reposync_core::sync_engine::SyncEngine::new(
                config.clone(),
                db,
                svn_client,
                git_client,
                Arc::new(identity),
            );

            let spinner = indicatif::ProgressBar::new_spinner();
            spinner.set_message("Running sync cycle...");
            spinner.enable_steady_tick(std::time::Duration::from_millis(100));

            let result = engine
                .run_sync_cycle()
                .await
                .map_err(|e| anyhow::anyhow!("sync cycle failed: {}", e))?;

            spinner.finish_and_clear();
            println!("Sync cycle completed:");
            println!("  SVN -> Git : {} operations", result.svn_to_git_count);
            println!("  Git -> SVN : {} operations", result.git_to_svn_count);
            println!("  Conflicts  : {}", result.conflicts_detected);
            println!("  Auto-resolved: {}", result.conflicts_auto_resolved);
            println!("  Started at : {}", result.started_at);
            if let Some(ref completed) = result.completed_at {
                println!("  Completed  : {}", completed);
            }

            Ok(())
        }
    }
}

fn cmd_identity(config: &AppConfig, action: IdentityAction) -> Result<()> {
    let mapper =
        IdentityMapper::new(&config.identity).context("failed to initialize identity mapper")?;

    match action {
        IdentityAction::Lookup { svn_user } => {
            match mapper.svn_to_git(&svn_user) {
                Ok(identity) => {
                    println!("SVN user: {}", svn_user);
                    println!("Git name: {}", identity.name);
                    println!("Git email: {}", identity.email);
                }
                Err(e) => {
                    println!("No mapping found for SVN user '{}': {}", svn_user, e);
                }
            }
            Ok(())
        }
    }
}

fn cmd_audit(db: &Database, limit: u32) -> Result<()> {
    let entries = db
        .list_audit_log(limit, 0)
        .context("failed to list audit entries")?;

    if entries.is_empty() {
        println!("No audit log entries found.");
        return Ok(());
    }

    println!("{:<22} {:<20} DETAILS", "TIMESTAMP", "ACTION");
    println!("{}", "-".repeat(80));

    for entry in &entries {
        println!(
            "{:<22} {:<20} {}",
            entry.created_at,
            entry.action,
            truncate(entry.details.as_deref().unwrap_or(""), 50),
        );
    }

    println!();
    println!("{} entries shown", entries.len());

    Ok(())
}

// ---------------------------------------------------------------------------
// Utilities
// ---------------------------------------------------------------------------

fn truncate(s: &str, max_len: usize) -> String {
    if s.len() <= max_len {
        s.to_string()
    } else {
        format!("{}...", &s[..max_len.saturating_sub(3)])
    }
}

#[cfg(test)]
mod conflicts_resolve_args_tests {
    use super::{Cli, Commands, ConflictsAction};
    use clap::Parser;

    fn parse(args: &[&str]) -> Result<Cli, clap::Error> {
        Cli::try_parse_from(
            ["reposync", "conflicts", "resolve", "c1"]
                .iter()
                .chain(args),
        )
    }

    #[test]
    fn resolve_takes_exactly_one_of_a_side_and_a_content_file() {
        for args in [&["--accept", "git"][..], &["--content-file", "merged.txt"]] {
            let cli = parse(args).unwrap_or_else(|error| panic!("{args:?}: {error}"));
            let Commands::Conflicts {
                action:
                    ConflictsAction::Resolve {
                        accept,
                        content_file,
                        ..
                    },
            } = cli.command
            else {
                panic!("{args:?} did not parse as conflicts resolve");
            };
            assert_ne!(accept.is_some(), content_file.is_some(), "{args:?}");
        }
        assert!(parse(&[]).is_err(), "neither option");
        assert!(
            parse(&["--accept", "git", "--content-file", "merged.txt"]).is_err(),
            "both options"
        );
    }
}

#[cfg(test)]
mod load_config_tests {
    use super::load_config_for;

    fn write_config(dir: &std::path::Path, branch: &str) -> std::path::PathBuf {
        let path = dir.join("config.toml");
        std::fs::write(
            &path,
            format!(
                "[daemon]\n[svn]\nurl = \"https://svn.example.com/repo\"\nusername = \"u\"\n\
                 [github]\nrepo = \"acme/repo\"\ndefault_branch = \"{branch}\"\n"
            ),
        )
        .unwrap();
        path
    }

    #[test]
    fn writer_commands_refuse_an_unusable_default_branch() {
        let dir = tempfile::tempdir().unwrap();
        let bad = write_config(dir.path(), "refs/heads/main");
        let error = load_config_for(&bad, true).unwrap_err();
        assert!(
            format!("{error:#}").contains("github.default_branch"),
            "{error:#}"
        );
        // Read-only commands still load it, so status and audit keep working.
        load_config_for(&bad, false).unwrap();
        load_config_for(&write_config(dir.path(), "main"), true).unwrap();
    }
}
