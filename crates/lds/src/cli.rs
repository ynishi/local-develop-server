//! CLI subcommands for `lds`.
//!
//! Entry point: `run()` — called from `main()` when CLI arguments are present.
//! Provides `recipe-dir add|list|remove` to manage `~/.config/lds/config.toml`,
//! and `pack create|restore|inspect|verify` to move a whole project between
//! machines and check the archive that carried it.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use lds_core::config::{Config, tilde_expand};
use lds_pack::{
    Attention, CreateOptions, Manifest, Outcome, PackRules, RestoreOptions, RestoreReport,
    RuleOverrides, Selection,
};

use crate::pack_report::{
    CreateOutput, InspectOutput, RestoreOutput, VerifyOutput, overrides_from_config,
};

// ---------------------------------------------------------------------------
// CLI structure
// ---------------------------------------------------------------------------

/// lds — local develop server
#[derive(Debug, Parser)]
#[command(name = "lds", about = "Local develop server CLI")]
pub struct Cli {
    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Debug, Subcommand)]
pub enum Commands {
    /// Manage global recipe directories stored in `~/.config/lds/config.toml`.
    #[command(name = "recipe-dir")]
    RecipeDir {
        #[command(subcommand)]
        action: RecipeDirAction,
    },
    /// Bundle a whole project — `.git` and untracked local state — into one archive.
    Pack {
        #[command(subcommand)]
        action: PackAction,
    },
}

#[derive(Debug, Subcommand)]
pub enum PackAction {
    /// Pack a project directory into a single archive.
    Create {
        /// Project root to pack (default: current directory).
        #[arg(long)]
        root: Option<String>,
        /// Destination archive (default: `<project>-<timestamp>.pack` here).
        #[arg(long, short)]
        out: Option<String>,
        /// zstd compression level.
        #[arg(long, default_value_t = lds_pack::DEFAULT_COMPRESSION_LEVEL)]
        level: i32,
        /// Report what would be packed and skipped, without writing an archive.
        #[arg(long)]
        dry_run: bool,
        /// Treat files matching GLOB as secrets for this run only (repeatable).
        #[arg(long = "secret-glob", value_name = "GLOB")]
        secret_glob: Vec<String>,
        /// Drop directories matching GLOB as caches for this run only (repeatable).
        #[arg(long = "cache-dir", value_name = "GLOB")]
        cache_dir: Vec<String>,
        /// Pack files matching GLOB even if a secret or cache rule names them,
        /// for this run only (repeatable).
        #[arg(long = "keep", value_name = "GLOB")]
        keep: Vec<String>,
        /// Leave symlinks matching GLOB out of the link report for this run
        /// only (repeatable).
        #[arg(long = "no-link-report", value_name = "GLOB")]
        no_link_report: Vec<String>,
        /// Print one JSON document (the same fields the MCP tool returns)
        /// instead of text.
        #[arg(long)]
        json: bool,
        /// Exit 3 when the pack succeeded but has items needing attention.
        #[arg(long)]
        exit_code: bool,
    },
    /// Restore a pack into a directory.
    ///
    /// Give paths or globs after the archive to restore only what they select.
    Restore {
        /// Archive to restore.
        archive: String,
        /// Restore only these paths or globs (relative to the project root; a
        /// directory selects everything under it). `*` stays within one path
        /// component, `**` crosses them. Default: the whole archive. A pattern
        /// that matches nothing is an error and nothing is written.
        #[arg(value_name = "PATHS")]
        paths: Vec<String>,
        /// Destination directory (default: the project name, here).
        #[arg(long)]
        into: Option<String>,
        /// Unpack even if the destination exists (overwrites; never deletes
        /// files the pack does not carry).
        #[arg(long)]
        force: bool,
        /// Report what the restore would do here, without writing anything.
        #[arg(long)]
        dry_run: bool,
        /// Print one JSON document (the same fields the MCP tool returns)
        /// instead of text.
        #[arg(long)]
        json: bool,
        /// Exit 3 when the restore succeeded but has items needing attention.
        #[arg(long)]
        exit_code: bool,
    },
    /// Show what a pack contains without unpacking it.
    ///
    /// Reads only the manifest; it does not check the archive is intact.
    Inspect {
        /// Archive to inspect.
        archive: String,
        /// Also list every packed path (reads the whole archive).
        #[arg(long)]
        files: bool,
        /// Print one JSON document (the same fields the MCP tool returns)
        /// instead of text.
        #[arg(long)]
        json: bool,
        /// Exit 3 when the archive has items needing attention. Reads the whole
        /// archive, as `--files` does, so the items its trailer records count.
        #[arg(long)]
        exit_code: bool,
    },
    /// Check a pack against the digests it carries.
    ///
    /// Reads the whole archive and needs nothing else. Exits 1 when the archive
    /// is damaged or inconsistent; an archive written before digests existed
    /// reports that there is nothing to check and exits 0.
    Verify {
        /// Archive to verify.
        archive: String,
        /// Print one JSON document (the same fields the MCP tool returns)
        /// instead of text.
        #[arg(long)]
        json: bool,
        /// Exit 3 when the archive is intact but has items needing attention,
        /// which includes an archive with nothing to check it against.
        #[arg(long)]
        exit_code: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum RecipeDirAction {
    /// Add a directory to the global recipe dirs list.
    Add {
        /// Path to the recipe directory (tilde is expanded automatically).
        path: String,
    },
    /// List all configured global recipe directories.
    List,
    /// Remove a directory from the global recipe dirs list.
    Remove {
        /// Path to remove (tilde is expanded; must match an entry exactly).
        path: String,
    },
}

// ---------------------------------------------------------------------------
// Public entry point
// ---------------------------------------------------------------------------

/// Execute the CLI subcommand parsed from `std::env::args`.
///
/// # Returns
///
/// The process exit code the run asks for, which `main()` exits with when it is
/// not zero. It is non-zero only when a `--exit-code` flag was given and the run
/// succeeded with items needing attention (see [`exit_code`]).
///
/// # Errors
///
/// Returns an `anyhow::Error` on any I/O or config error; `main()` prints the
/// message to stderr and exits with code 1.
pub fn run() -> Result<u8> {
    let cli = Cli::parse();
    match cli.command {
        Commands::RecipeDir { action } => handle_recipe_dir(action).map(|()| 0),
        Commands::Pack { action } => handle_pack(action),
    }
}

/// The exit code a finished run asks for.
///
/// The one place an [`Outcome`] becomes a number:
///
/// | outcome | `--exit-code` | code |
/// |---|---|---|
/// | success | either | 0 |
/// | attention | not given | 0 |
/// | attention | given | 3 |
/// | failure | either | 1 |
///
/// 2 is clap's own, for a usage error, and never comes from here. Without the
/// flag a run that succeeded exits 0 even with items to look at, which is what
/// it did before the flag existed.
fn exit_code(outcome: Outcome, flag: bool) -> u8 {
    match outcome {
        Outcome::Success => 0,
        Outcome::Attention if flag => 3,
        Outcome::Attention => 0,
        Outcome::Failure => 1,
    }
}

/// Print a value as one pretty JSON document on stdout, and nothing else.
fn print_json<T: serde::Serialize>(value: &T) -> Result<()> {
    println!(
        "{}",
        serde_json::to_string_pretty(value).context("failed to serialize the result")?
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Determine the default config.toml path (`~/.config/lds/config.toml`).
fn default_config_path() -> Result<PathBuf> {
    let home = dirs::home_dir().context("HOME directory is not set")?;
    Ok(home.join(".config/lds/config.toml"))
}

/// Handle `recipe-dir add|list|remove`.
fn handle_recipe_dir(action: RecipeDirAction) -> Result<()> {
    match action {
        RecipeDirAction::Add { path } => cmd_add(&path),
        RecipeDirAction::List => cmd_list(),
        RecipeDirAction::Remove { path } => cmd_remove(&path),
    }
}

/// `recipe-dir add <path>`: tilde-expand → absolute → deduplicate → patch-safe write.
fn cmd_add(raw: &str) -> Result<()> {
    // 1. Expand tilde (crux 2: tilde literal must not reach disk).
    let expanded = tilde_expand(raw).with_context(|| format!("failed to expand path '{raw}'"))?;

    // 2. Make absolute (works even if the directory does not exist yet).
    let abs = std::path::absolute(&expanded)
        .with_context(|| format!("failed to make path absolute: {}", expanded.display()))?;

    // 3. Load current config (missing file → empty default).
    let config_path = default_config_path()?;
    let mut config = Config::load_or_default();

    // 4. Deduplicate — no-op with warning when already present.
    if config.recipes.dirs.contains(&abs) {
        eprintln!(
            "warn: '{}' is already in recipes.dirs — skipping",
            abs.display()
        );
        return Ok(());
    }

    // 5. Append and write back (patch-safe via toml_edit).
    config.recipes.dirs.push(abs.clone());
    Config::save(&config_path, &config.recipes.dirs)
        .with_context(|| format!("failed to save config at {}", config_path.display()))?;

    println!("added: {}", abs.display());
    Ok(())
}

/// `recipe-dir list`: print one path per line in declaration order.
fn cmd_list() -> Result<()> {
    let config = Config::load_or_default();
    for dir in &config.recipes.dirs {
        println!("{}", dir.display());
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// pack
// ---------------------------------------------------------------------------

/// Handle `pack create|restore|inspect|verify`.
///
/// Returns the exit code the run asks for; see [`exit_code`].
fn handle_pack(action: PackAction) -> Result<u8> {
    match action {
        PackAction::Create {
            root,
            out,
            level,
            dry_run,
            secret_glob,
            cache_dir,
            keep,
            no_link_report,
            json,
            exit_code: flag,
        } => cmd_pack_create(
            root,
            out,
            level,
            dry_run,
            RuleOverrides {
                secret_globs: secret_glob,
                cache_dirs: cache_dir,
                keep,
                no_link_report,
            },
            Format::of(json),
            flag,
        ),
        PackAction::Restore {
            archive,
            paths,
            into,
            force,
            dry_run,
            json,
            exit_code: flag,
        } => cmd_pack_restore(
            &archive,
            &paths,
            into,
            force,
            dry_run,
            Format::of(json),
            flag,
        ),
        PackAction::Inspect {
            archive,
            files,
            json,
            exit_code: flag,
        } => cmd_pack_inspect(&archive, files, Format::of(json), flag),
        PackAction::Verify {
            archive,
            json,
            exit_code: flag,
        } => cmd_pack_verify(&archive, Format::of(json), flag),
    }
}

/// How a pack command reports its result on stdout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Format {
    /// Lines for a person.
    Text,
    /// One JSON document, and nothing else.
    Json,
}

impl Format {
    fn of(json: bool) -> Self {
        if json { Self::Json } else { Self::Text }
    }
}

/// `pack create`: classify the project, write the archive, report what was left out.
fn cmd_pack_create(
    root: Option<String>,
    out: Option<String>,
    level: i32,
    dry_run: bool,
    invocation: RuleOverrides,
    format: Format,
    exit_flag: bool,
) -> Result<u8> {
    let root = match root {
        Some(raw) => resolve_arg_path(&raw)?,
        None => std::env::current_dir().context("failed to read current directory")?,
    };

    let out = match out {
        Some(raw) => resolve_arg_path(&raw)?,
        None => default_pack_name(&root, &jiff::ZonedDateTime::now()),
    };

    let global = overrides_from_config(&Config::load_or_default());
    let rules = PackRules::layered(&global, &invocation)
        .context("invalid [pack] configuration or command-line rule")?;
    // The config line is about config alone, as it was before the flags
    // existed (it counted only the three lists `is_customized` reports on).
    let customized =
        !global.secret_globs.is_empty() || !global.keep.is_empty() || !global.cache_dirs.is_empty();
    let from_command_line = !invocation.is_empty();

    let mut opts = CreateOptions::new(&root, &out, env!("CARGO_PKG_VERSION"));
    opts.compression_level = level;
    opts.rules = rules;
    opts.dry_run = dry_run;

    let report = lds_pack::create(&opts).context("failed to create pack")?;
    let code = exit_code(report.outcome(), exit_flag);
    if format == Format::Json {
        print_json(&CreateOutput::from(&report))?;
        return Ok(code);
    }
    let m = &report.manifest;

    if report.dry_run {
        println!(
            "dry run: {} -> {} (nothing written)",
            root.display(),
            out.display()
        );
        println!(
            "  would pack {} files, {} symlinks, {}",
            m.stats.file_count,
            m.stats.symlink_count,
            human_bytes(m.stats.total_bytes)
        );
    } else {
        println!(
            "packed: {} -> {}",
            root.display(),
            report.out_path.display()
        );
        // What went in, not the scan's plan: a path dropped while packing is
        // in the manifest's stats but not in the archive.
        println!(
            "  {} files, {} symlinks, {} -> {}",
            report.written.file_count,
            report.written.symlink_count,
            human_bytes(report.written.total_bytes),
            human_bytes(report.compressed_bytes)
        );
    }

    if customized {
        println!("  (with [pack] overrides from config.toml)");
    }
    if from_command_line {
        println!("  (with rules from the command line)");
    }

    print_manifest_notes(m);

    print_changed_during_pack(&report.attention);
    if !report.dropped_during_pack.is_empty() {
        println!("\nnot packed — changed before it could be read:");
        for d in &report.dropped_during_pack {
            println!("  {}  ({})", d.path, d.cause.describe());
        }
    }
    Ok(code)
}

/// `pack restore`: unpack, repair worktree pointers, report what needs attention.
///
/// With `paths`, only what they select is restored and no worktree is wired.
fn cmd_pack_restore(
    archive: &str,
    paths: &[String],
    into: Option<String>,
    force: bool,
    dry_run: bool,
    format: Format,
    exit_flag: bool,
) -> Result<u8> {
    let archive = resolve_arg_path(archive)?;
    let selection = Selection::only(paths).context("invalid path pattern")?;

    let dest = match into {
        Some(raw) => resolve_arg_path(&raw)?,
        None => {
            let manifest = lds_pack::inspect(&archive)
                .with_context(|| format!("failed to read {}", archive.display()))?;
            std::env::current_dir()
                .context("failed to read current directory")?
                .join(manifest.project_name)
        }
    };

    let opts = RestoreOptions {
        archive: archive.clone(),
        dest,
        force,
        dry_run,
        selection,
    };
    let report = lds_pack::restore(&opts).context("failed to restore pack")?;
    let code = exit_code(report.outcome(), exit_flag);
    if format == Format::Json {
        print_json(&RestoreOutput::from(&report))?;
        return Ok(code);
    }

    // A partial restore says so on its first line; a whole one reads as ever.
    let partial = match report.selection_patterns.len() {
        0 => None,
        n => Some(format!("partial: {n} pattern(s)")),
    };
    if report.dry_run {
        println!(
            "dry run: restore {} -> {} ({}nothing written)",
            archive.display(),
            report.dest.display(),
            partial.as_ref().map_or(String::new(), |p| format!("{p}, "))
        );
        println!("  would write {} entries", report.entries_written);
        if report.destination_exists {
            // Every file the selection leaves alone stays, by definition, so a
            // partial restore does not count them.
            let remain = if partial.is_some() {
                String::new()
            } else {
                format!(", {} would remain untouched", report.would_remain.len())
            };
            println!(
                "  destination exists: {} file(s) would be replaced{remain}{}",
                report.would_overwrite.len(),
                if force { "" } else { " (needs --force)" }
            );
        }
    } else {
        println!(
            "restored{}: {} -> {} ({} entries)",
            partial
                .as_ref()
                .map_or(String::new(), |p| format!(" ({p})")),
            archive.display(),
            report.dest.display(),
            report.entries_written
        );
    }
    if !report.rewritten_worktrees.is_empty() {
        println!(
            "  {} worktree pointers: {}",
            if report.dry_run {
                "would rewrite"
            } else {
                "rewrote"
            },
            report.rewritten_worktrees.join(", ")
        );
    }

    print_restore_attention(&report);
    Ok(code)
}

/// `pack inspect`: read the manifest, optionally list every packed path.
///
/// `--exit-code` reads the whole archive too, with or without `--files`: the
/// items the trailer records (paths dropped while the pack ran) are only known
/// from the end of the archive, and an exit status that ignored them because
/// nobody looked would call a pack with lost paths a clean one.
fn cmd_pack_inspect(archive: &str, files: bool, format: Format, exit_flag: bool) -> Result<u8> {
    let archive = resolve_arg_path(archive)?;
    let report = lds_pack::inspect_report(&archive, files || exit_flag)
        .with_context(|| format!("failed to read {}", archive.display()))?;
    let code = exit_code(report.outcome(), exit_flag);
    if format == Format::Json {
        print_json(&InspectOutput::from_report(&report, files))?;
        return Ok(code);
    }
    let m = &report.record.head;

    println!("archive: {}", archive.display());
    println!("  project     {}", m.project_name);
    println!("  created     {}", m.created_at);
    println!("  source      {}", m.source_root);
    println!("  lds         {}", m.lds_version);
    println!("  format      {}", m.format_version);
    println!(
        "  payload     {} files, {} symlinks, {}",
        m.stats.file_count,
        m.stats.symlink_count,
        human_bytes(m.stats.total_bytes)
    );
    // Said out loud because the rest of this output reads like a clean bill of
    // health, and it is only the head of the archive.
    println!("  integrity   not checked — run `lds pack verify`");

    print_manifest_notes(m);
    print_changed_during_pack(&report.attention);
    print_dropped_during_pack(&report.attention);

    if files {
        println!();
        for path in report.files.iter().flatten() {
            println!("{path}");
        }
    }

    Ok(code)
}

/// `pack verify`: read the whole archive and check it against its own digests.
///
/// The verdict is printed before the exit status is decided, so a failing run
/// still says what failed. A damaged archive is exit 1, like every other
/// failure here; an archive with nothing to check against is exit 0 — unless
/// `--exit-code` asks for it to be called out, since nothing is known to be
/// wrong with it but nothing is known to be right either.
fn cmd_pack_verify(archive: &str, format: Format, exit_flag: bool) -> Result<u8> {
    use lds_pack::{UnverifiableReason, VerifyOutcome};

    let archive = resolve_arg_path(archive)?;
    let report = lds_pack::verify_archive(&archive)
        .with_context(|| format!("failed to verify {}", archive.display()))?;

    if format == Format::Json {
        print_json(&VerifyOutput::from_report(
            &archive.display().to_string(),
            &report,
        ))?;
        if report.is_failure() {
            anyhow::bail!("{} failed verification", archive.display());
        }
        return Ok(exit_code(report.outcome(), exit_flag));
    }

    println!("archive: {}", archive.display());
    match &report.outcome {
        VerifyOutcome::Verified { entries } => {
            println!("verified: {entries} entries match the archive's own digests");
        }
        VerifyOutcome::Unverifiable(UnverifiableReason::NoDigest) => {
            println!(
                "unverifiable: this archive records no digests (written before archives carried them), nothing to check it against"
            );
        }
        VerifyOutcome::Unverifiable(UnverifiableReason::UnknownDigest) => {
            println!(
                "unverifiable: this archive records digests in a format this lds does not know, nothing to check it against"
            );
        }
        VerifyOutcome::Failed(problems) => {
            println!("FAILED:");
            for problem in problems {
                println!("  {problem}");
            }
        }
    }

    print_changed_during_pack(&report.attention);
    print_dropped_during_pack(&report.attention);

    if report.is_failure() {
        anyhow::bail!("{} failed verification", archive.display());
    }
    Ok(exit_code(report.outcome(), exit_flag))
}

/// Print the files an archive's trailer says changed while they were packed.
///
/// They are in the archive, as read; the list says what to distrust. It is the
/// attention list's items, so a file whose only change is that an editor saved
/// over it after the scan is not named here (the JSON still lists it). Prints
/// nothing for an archive without any.
fn print_changed_during_pack(attention: &[Attention]) {
    let changed = changed_during_pack(attention);
    if !changed.is_empty() {
        println!("\nchanged while being packed (packed as read):");
        for (path, changes) in changed {
            println!("  {path}  ({})", lds_pack::describe_changes(changes));
        }
    }
}

/// The files a trailer says changed while they were packed, with how.
fn changed_during_pack(attention: &[Attention]) -> Vec<(&String, &[lds_pack::ChangeKind])> {
    attention
        .iter()
        .filter_map(|a| match a {
            Attention::ChangedDuringPack { path, changes } => Some((path, changes.as_slice())),
            _ => None,
        })
        .collect()
}

/// Print the paths an archive's trailer says were lost while it was packed.
///
/// Prints nothing for an archive without any, which includes every archive
/// written before trailers and every report that did not read the trailer.
fn print_dropped_during_pack(attention: &[Attention]) {
    let dropped = dropped_during_pack(attention);
    if !dropped.is_empty() {
        println!("\nnot packed — changed before it could be read:");
        for (path, cause) in dropped {
            println!("  {path}  ({})", cause.describe());
        }
    }
    if let Some(detail) = trailer_unreadable(attention) {
        println!(
            "\nthe archive's trailer could not be read ({detail}); paths lost while packing are unknown"
        );
    }
}

/// The paths a trailer says were lost while packing, with why.
fn dropped_during_pack(attention: &[Attention]) -> Vec<(&String, &lds_pack::DropCause)> {
    attention
        .iter()
        .filter_map(|a| match a {
            Attention::DroppedDuringPack { path, cause } => Some((path, cause)),
            _ => None,
        })
        .collect()
}

/// Why the archive's trailer could not be understood, if that is on the list.
fn trailer_unreadable(attention: &[Attention]) -> Option<&str> {
    attention.iter().find_map(|a| match a {
        Attention::TrailerUnreadable { detail } => Some(detail.as_str()),
        _ => None,
    })
}

/// Print the parts of a manifest an operator has to act on.
fn print_manifest_notes(m: &Manifest) {
    if !m.skipped_secret.is_empty() {
        println!("\nnot packed — secrets (move these yourself):");
        for s in &m.skipped_secret {
            println!("  {}  ({})", s.path, s.reason);
        }
    }

    if !m.skipped_cache.is_empty() {
        println!("\nnot packed — caches (regenerable):");
        for c in &m.skipped_cache {
            println!(
                "  {}  ({} files, {})  ({})",
                c.path,
                c.file_count,
                human_bytes(c.total_bytes),
                c.reason
            );
            for s in &c.secrets {
                println!("      credential inside, dropped with it: {}", s.path);
            }
        }
    }

    if !m.skipped_noise.is_empty() {
        println!("\nnot packed — OS debris ({}):", m.skipped_noise.len());
        for s in &m.skipped_noise {
            println!("  {}", s.path);
        }
    }

    if !m.skipped_special.is_empty() {
        println!("\nnot packed — special files (sockets, fifos, devices):");
        for s in &m.skipped_special {
            println!("  {}  ({})", s.path, s.kind);
        }
    }

    if !m.symlinks.is_empty() {
        let outside = m.symlinks.iter().filter(|s| s.outside_root).count();
        println!(
            "\nsymlinks: {} recorded ({outside} pointing outside the project)",
            m.symlinks.len()
        );
        for s in m.symlinks.iter().filter(|s| s.outside_root) {
            println!("  {} -> {}", s.path, s.target);
        }
    }

    if !m.no_link_report_applied.is_empty() {
        // The heading names config, as it always has, unless this run also
        // took such a rule from the command line — then it names neither.
        if m.command_line_rules.no_link_report.is_empty() {
            println!("\nlink reports suppressed by [pack] no_link_report:");
        } else {
            println!("\nlink reports suppressed by no_link_report rules:");
        }
        for glob in &m.no_link_report_applied {
            println!("  {glob}");
        }
    }

    if !m.kept_over_secret.is_empty() {
        println!("\npacked despite a secret rule, on a keep rule's say-so:");
        for k in &m.kept_over_secret {
            println!(
                "  {} (keep `{}` over secret `{}`)",
                k.path, k.keep_pattern, k.secret_pattern
            );
        }
    }

    if !m.worktrees.is_empty() {
        println!("\nworktrees:");
        for w in &m.worktrees {
            let state = if w.included {
                "packed"
            } else {
                "beside the project, packed separately"
            };
            println!("  {}  ({state})", w.name);
            if !w.included {
                println!("    was at {}", w.source_path);
            }
        }
    }

    let cl = &m.command_line_rules;
    if !cl.is_empty() {
        println!("\nrules given on the command line for this run:");
        // Said in words rather than as flag names, so the flags have one
        // spelling — clap's.
        for (what, list) in [
            ("treated as a secret", &cl.secret_globs),
            ("treated as a cache", &cl.cache_dirs),
            ("kept despite a rule", &cl.keep),
            ("links not reported", &cl.no_link_report),
        ] {
            for glob in list {
                println!("  {glob}  ({what})");
            }
        }
    }

    if let Some(origin) = &m.worktree_of {
        println!("\nthis pack is a worktree named '{}'", origin.name);
        println!("  of the repository at {}", origin.parent_root);
        println!("  restore that beside this one and the pair wires itself up");
    }
}

/// Print the follow-up a restore leaves to the operator.
fn print_restore_attention(report: &RestoreReport) {
    if !report.needs_attention() {
        return;
    }

    println!(
        "\n{}:",
        if report.dry_run {
            "would need attention"
        } else {
            "needs attention"
        }
    );

    if report.dry_run && report.destination_exists {
        if !report.would_overwrite.is_empty() {
            println!(
                "  {} existing file(s) would be replaced:",
                report.would_overwrite.len()
            );
            for p in report.would_overwrite.iter().take(5) {
                println!("    {p}");
            }
            if report.would_overwrite.len() > 5 {
                println!("    … and {} more", report.would_overwrite.len() - 5);
            }
        }
        if !report.would_remain.is_empty() {
            println!(
                "  {} existing file(s) the pack does not carry would REMAIN (restore overwrites, it does not wipe):",
                report.would_remain.len()
            );
            for p in report.would_remain.iter().take(5) {
                println!("    {p}");
            }
            if report.would_remain.len() > 5 {
                println!("    … and {} more", report.would_remain.len() - 5);
            }
        }
    }

    if !report.dangling_symlinks.is_empty() {
        println!(
            "  {} symlink(s) {} dangle here:",
            report.dangling_symlinks.len(),
            if report.dry_run { "would" } else { "" }
        );
        for s in &report.dangling_symlinks {
            println!("    {} -> {}", s.path, s.target);
        }
    }

    if !report.link_reports_suppressed.is_empty() {
        println!(
            "  note: this pack suppressed link reporting under {} — links there were restored but never checked",
            report.link_reports_suppressed.join(", ")
        );
    }

    if !report.missing_worktrees.is_empty() {
        println!(
            "  worktrees registered outside the project root, not found here: {}",
            report.missing_worktrees.join(", ")
        );
        println!("    restore their own packs beside this one and the wiring completes");
    }

    if !report.conflicting_worktrees.is_empty() {
        println!("  worktree wiring stopped — the counterpart's place is occupied:");
        for c in &report.conflicting_worktrees {
            println!("    {} at {}: {}", c.name, c.path, c.found);
        }
        println!("    nothing was written there; move the occupant or restore elsewhere");
    }

    if !report.hard_links_not_created.is_empty() {
        println!(
            "  {} hard link(s) {} created — a hard link names a file rather than carrying one, so what it points at is decided here, not by the pack:",
            report.hard_links_not_created.len(),
            if report.dry_run {
                "would not be"
            } else {
                "were not"
            }
        );
        for h in &report.hard_links_not_created {
            println!("    {} -> {}", h.path, h.target);
            println!("      {}", h.command);
        }
        println!(
            "    look at each target first; run the command yourself if it is what you expect"
        );
    }

    if !report.pointers_not_restored.is_empty() {
        println!(
            "  {} worktree pointer file(s) {} written — they name paths on the machine the pack came from, and a partial restore wires nothing:",
            report.pointers_not_restored.len(),
            if report.dry_run {
                "would not be"
            } else {
                "were not"
            }
        );
        for p in &report.pointers_not_restored {
            println!("    {p}");
        }
        println!("    restore the whole pack to have them rewritten for the new location");
    }

    if let Some(parent) = &report.missing_worktree_parent {
        println!("  this pack is a worktree; its repository is not beside it here");
        println!("    it was at {parent}; restore that pack and the wiring completes");
    }

    if !report.secrets_not_carried.is_empty() {
        println!("  secrets were not carried; move them yourself:");
        for s in &report.secrets_not_carried {
            println!("    {}", s.path);
        }
    }

    let changed = changed_during_pack(&report.attention);
    if !changed.is_empty() {
        println!(
            "  {} file(s) changed while the pack was being made (packed as read):",
            changed.len()
        );
        for (path, changes) in changed {
            println!("    {path}  ({})", lds_pack::describe_changes(changes));
        }
    }

    let dropped = dropped_during_pack(&report.attention);
    if !dropped.is_empty() {
        println!(
            "  {} path(s) changed before they could be read when the pack was made:",
            dropped.len()
        );
        for (path, cause) in dropped {
            println!("    {path}  ({})", cause.describe());
        }
    }

    if let Some(detail) = trailer_unreadable(&report.attention) {
        println!(
            "  the pack's trailer could not be read ({detail}); paths lost when it was made are unknown"
        );
    }
}

/// Expand a tilde and make the path absolute.
fn resolve_arg_path(raw: &str) -> Result<PathBuf> {
    let expanded = tilde_expand(raw).with_context(|| format!("failed to expand path '{raw}'"))?;
    std::path::absolute(&expanded)
        .with_context(|| format!("failed to make path absolute: {}", expanded.display()))
}

/// Default archive name: `<project>-<timestamp>.pack` in the current directory.
/// The timestamp is the wall clock time of `now` in its own time zone.
fn default_pack_name(root: &Path, now: &jiff::ZonedDateTime) -> PathBuf {
    let name = root
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "project".to_string());
    let stamp = now.strftime("%Y%m%d-%H%M%S");
    PathBuf::from(format!("{name}-{stamp}.pack"))
}

/// Format a byte count with a binary unit suffix.
fn human_bytes(bytes: u64) -> String {
    const UNITS: &[&str] = &["B", "KiB", "MiB", "GiB", "TiB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} {}", UNITS[0])
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

/// `recipe-dir remove <path>`: expand → absolute → retain all non-matching → write back.
fn cmd_remove(raw: &str) -> Result<()> {
    // 1. Expand and absolutize the target path the same way `add` does.
    let expanded = tilde_expand(raw).with_context(|| format!("failed to expand path '{raw}'"))?;
    let target = std::path::absolute(&expanded)
        .with_context(|| format!("failed to make path absolute: {}", expanded.display()))?;

    // 2. Load current config.
    let config_path = default_config_path()?;
    let mut config = Config::load_or_default();

    // 3. Remove matching entries and detect if anything changed.
    let before = config.recipes.dirs.len();
    config.recipes.dirs.retain(|p| p != &target);

    if config.recipes.dirs.len() == before {
        eprintln!("error: '{}' not found in recipes.dirs", target.display());
        std::process::exit(1);
    }

    // 4. Write back (patch-safe).
    Config::save(&config_path, &config.recipes.dirs)
        .with_context(|| format!("failed to save config at {}", config_path.display()))?;

    println!("removed: {}", target.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The name carries the local time, not UTC: here the two differ in the date.
    #[test]
    fn test_default_pack_name_uses_local_time() {
        let now: jiff::ZonedDateTime = "2026-07-14T08:05:06+09:00[+09:00]".parse().expect("time");
        assert_eq!(
            default_pack_name(Path::new("/work/my-app"), &now),
            PathBuf::from("my-app-20260714-080506.pack")
        );
    }

    /// Every outcome, with and without `--exit-code`: the default stays what it
    /// was (0 for anything that succeeded), the flag adds 3 for attention, and a
    /// failure is 1 either way.
    #[test]
    fn test_exit_code_table() {
        let table = [
            (Outcome::Success, false, 0),
            (Outcome::Success, true, 0),
            (Outcome::Attention, false, 0),
            (Outcome::Attention, true, 3),
            (Outcome::Failure, false, 1),
            (Outcome::Failure, true, 1),
        ];
        for (outcome, flag, expected) in table {
            assert_eq!(exit_code(outcome, flag), expected, "{outcome:?} {flag}");
        }
    }

    /// The numbers 2 and 3 stay apart: 2 is clap's usage error and never comes
    /// from a finished run.
    #[test]
    fn test_no_outcome_maps_to_the_usage_code() {
        for outcome in [Outcome::Success, Outcome::Attention, Outcome::Failure] {
            for flag in [false, true] {
                assert_ne!(exit_code(outcome, flag), 2);
            }
        }
    }
}
