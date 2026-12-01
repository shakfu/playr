//! playr: a local terminal music player with a sampler, a tape looper and DJ decks.

use std::io::IsTerminal;
use std::path::PathBuf;
use std::process::ExitCode;

/// `println!` and `print!`, but a closed pipe, as `| head` leaves, ends playr
/// quietly rather than in a panic.
macro_rules! outln {
    ($($t:tt)*) => {{
        use std::io::Write as _;
        $crate::out_ok(writeln!(std::io::stdout(), $($t)*))
    }};
}
macro_rules! out {
    ($($t:tt)*) => {{
        use std::io::Write as _;
        $crate::out_ok(write!(std::io::stdout(), $($t)*))
    }};
}

fn out_ok(written: std::io::Result<()>) {
    match written {
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => std::process::exit(0),
        Err(e) => panic!("failed printing to stdout: {e}"),
        Ok(()) => {}
    }
}

mod analyze;

use playr_app::config::Program;

use clap::{Parser, Subcommand};
use playr::ui;
use playr_core::audio::Player;
use playr_core::db::{self, Track};
use playr_core::m3u;
use playr_core::scan;

/// A local music player with a sampler, a tape looper and DJ decks
///
/// With no command, browses the library; with paths, plays them.
#[derive(Parser)]
#[command(
    version,
    // Each subcommand name is a file `playr <path>` cannot play; `help` need not be one.
    disable_help_subcommand = true,
    override_usage = "playr [OPTIONS] [PATHS]...\n       playr [OPTIONS] <COMMAND>"
)]
struct Cli {
    /// Files or directories to play; directories are played recursively
    paths: Vec<PathBuf>,

    /// Use a different library file
    #[arg(long, global = true, value_name = "PATH")]
    db: Option<PathBuf>,

    /// Use a different settings file
    #[arg(long, global = true, value_name = "PATH")]
    settings: Option<PathBuf>,

    /// Play to this output device instead of the default, overriding the
    /// device setting; `playr devices` lists them
    #[arg(long, value_name = "ID")]
    device: Option<String>,

    /// Print the default settings and keys as one settings.toml, and exit
    #[arg(long, exclusive = true)]
    print_settings: bool,

    /// Print a completion script for SHELL (bash, zsh, fish, elvish,
    /// powershell), and exit
    #[arg(long, exclusive = true, value_name = "SHELL")]
    completions: Option<clap_complete::Shell>,

    /// Print the man page, in roff, and exit
    #[arg(long, exclusive = true)]
    man: bool,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Add directories to the library, creating it if there is none
    Scan {
        /// Directories to scan, recursively. With none, re-scans those recorded.
        #[arg(value_name = "DIR")]
        dirs: Vec<PathBuf>,
    },
    /// List the directories the library covers, or change them
    Roots {
        #[command(subcommand)]
        op: Option<RootsOp>,
    },
    /// Remove tracks under directories whose files are gone, with their marks
    Prune {
        /// Directories to check. With none, checks every directory previously scanned.
        #[arg(value_name = "DIR")]
        dirs: Vec<PathBuf>,
    },
    /// List byte-identical copies of tracks; --apply keeps one of each
    Dedupe {
        /// Remove the other copies' rows, moving their playlist places to the
        /// one kept; files stay on disk, and later scans pass them over
        #[arg(long)]
        apply: bool,
        /// Let later scans add every copy removed before
        #[arg(long, conflicts_with = "apply")]
        restore: bool,
    },
    /// Play everything matching a search; put a query that starts with - after --
    Search {
        /// Print the matches as a JSON array instead of playing them
        #[arg(long)]
        json: bool,
        /// Words to match, as in the / prompt; field:word matches one field
        #[arg(required = true, value_name = "QUERY")]
        query: Vec<String>,
    },
    /// Play a saved playlist
    Playlist {
        /// The playlist's name; quotes are optional
        #[arg(required = true, value_name = "NAME")]
        name: Vec<String>,
    },
    /// List saved playlists
    Playlists,
    /// Write a saved playlist as an M3U8 file, or to stdout with no FILE
    Export {
        /// The playlist's name; quote it if it has spaces
        name: String,
        /// Where to write it
        file: Option<PathBuf>,
        /// Replace FILE if it exists
        #[arg(long)]
        force: bool,
    },
    /// Save M3U or M3U8 files as playlists; tracks not in the library are
    /// left out and listed
    Import {
        #[arg(required = true, value_name = "FILE")]
        files: Vec<PathBuf>,
        /// The playlist's name, for one file; else its #PLAYLIST line or its
        /// file name
        #[arg(long)]
        name: Option<String>,
    },
    /// The loop library: directories of precut loops, kept apart from the tracks
    Loops {
        #[command(subcommand)]
        op: LoopsOp,
    },
    /// Show which formats this build can decode
    Formats,
    /// List output devices, by the ID --device and the device setting take;
    /// `>` marks the one playr plays to, `*` the system default
    Devices,
    /// Decode library tracks once, recording checks, loudness and tempo;
    /// files are only read. Runs beside a playing playr
    Analyze {
        /// Files or directories in the library. With none, every track.
        #[arg(value_name = "PATH")]
        paths: Vec<PathBuf>,
        /// Analyse tracks again even when nothing changed since
        #[arg(long)]
        force: bool,
        /// Print what is recorded, decoding nothing
        #[arg(long)]
        report: bool,
        /// Print the findings as JSON
        #[arg(long)]
        json: bool,
        /// Files to decode at once; the default leaves one processor free
        #[arg(long, value_name = "N")]
        jobs: Option<usize>,
    },
}

#[derive(Subcommand)]
enum RootsOp {
    /// Record a directory and scan it, as `playr scan DIR` does
    Add {
        #[arg(required = true, value_name = "DIR")]
        dirs: Vec<PathBuf>,
    },
    /// Forget a directory, and the tracks and marks under it
    Rm {
        #[arg(required = true, value_name = "DIR")]
        dirs: Vec<PathBuf>,
    },
}

#[derive(Subcommand)]
enum LoopsOp {
    /// Add directories of loops; with none, re-scans those recorded
    Scan {
        #[arg(value_name = "DIR")]
        dirs: Vec<PathBuf>,
        /// Take tracks under the directories out of the audio library, with
        /// their playlist places and marks
        #[arg(long = "move")]
        move_tracks: bool,
    },
    /// List the loop directories
    Roots,
    /// Forget a loop directory and the loops under it
    Rm {
        #[arg(required = true, value_name = "DIR")]
        dirs: Vec<PathBuf>,
    },
    /// Remove loops whose files are gone; with no DIR, under every loop directory
    Prune {
        #[arg(value_name = "DIR")]
        dirs: Vec<PathBuf>,
    },
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("playr: {e}");
            ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli) -> Result<ExitCode, Box<dyn std::error::Error>> {
    // `exclusive` refuses other options, but not a command.
    if (cli.completions.is_some() || cli.man) && cli.command.is_some() {
        return Err("--completions and --man take no command".into());
    }
    if let Some(shell) = cli.completions {
        let mut cmd = <Cli as clap::CommandFactory>::command();
        clap_complete::generate(shell, &mut cmd, "playr", &mut std::io::stdout());
        return Ok(ExitCode::SUCCESS);
    }
    if cli.man {
        let cmd = <Cli as clap::CommandFactory>::command();
        let mut page = Vec::new();
        clap_mangen::Man::new(cmd).render(&mut page)?;
        out!("{}", String::from_utf8_lossy(&page));
        return Ok(ExitCode::SUCCESS);
    }
    // Before the settings are read, so a broken file cannot stop it.
    if cli.print_settings {
        // `exclusive` refuses other options, but not a command.
        if cli.command.is_some() {
            return Err("--print-settings takes no command".into());
        }
        out!("{}", playr_app::config::default_text());
        return Ok(ExitCode::SUCCESS);
    }
    // Read whatever the command, so a bad file is seen early. Only playback
    // uses it; a command that does not warns and runs, so scripts still work.
    let plays = matches!(
        cli.command,
        None | Some(Command::Search { json: false, .. } | Command::Playlist { .. })
    );
    let config = match (&cli.settings, playr_app::config::default_path()) {
        (Some(path), _) => playr_app::config::Config::load_for(Program::Terminal, path, true),
        (None, Some(path)) => playr_app::config::Config::load_for(Program::Terminal, &path, false),
        (None, None) => Ok(playr_app::config::Config::default()),
    };
    let mut config = match config {
        Ok(config) => config,
        Err(errors) => {
            let label = if plays { "playr" } else { "playr: warning" };
            for e in errors {
                eprintln!("{label}: {e}");
            }
            if plays {
                return Ok(ExitCode::FAILURE);
            }
            playr_app::config::Config::default()
        }
    };
    // In the settings, so the tape plays where the player does.
    if cli.device.is_some() {
        config.settings.device = cli.device.clone();
    }

    if let Some(Command::Formats) = cli.command {
        print_formats();
        return Ok(ExitCode::SUCCESS);
    }
    if let Some(Command::Devices) = cli.command {
        print_devices(config.settings.device.as_deref())?;
        return Ok(ExitCode::SUCCESS);
    }

    // One playr at a time, terminal or window; reading the library needs no
    // claim. Held until `run` returns.
    // `analyze` writes only its own tables, which no running playr caches.
    let reads_only = matches!(
        cli.command,
        Some(
            Command::Playlists
                | Command::Export { .. }
                | Command::Search { json: true, .. }
                | Command::Roots { op: None }
                | Command::Loops { op: LoopsOp::Roots }
                | Command::Analyze { .. }
        )
    );
    let _instance = if reads_only {
        None
    } else {
        Some(playr_app::instance::claim()?)
    };

    // Only `scan` creates the library. Without one, everything else runs on an
    // empty in-memory library, so playing a file leaves nothing behind.
    let db_path = cli.db.unwrap_or_else(db::default_path);
    let scanning = matches!(
        cli.command,
        Some(
            Command::Scan { .. }
                | Command::Loops {
                    op: LoopsOp::Scan { .. }
                }
                | Command::Roots {
                    op: Some(RootsOp::Add { .. })
                }
        )
    );
    if matches!(
        cli.command,
        Some(
            Command::Prune { .. }
                | Command::Dedupe { .. }
                | Command::Analyze { .. }
                | Command::Export { .. }
                | Command::Import { .. }
                | Command::Roots {
                    op: None | Some(RootsOp::Rm { .. })
                }
                | Command::Loops {
                    op: LoopsOp::Roots | LoopsOp::Rm { .. } | LoopsOp::Prune { .. }
                }
        )
    ) && !db_path.try_exists()?
    {
        return Err(format!("no library at {}", db_path.display()).into());
    }
    // A bare `playr scan` covers the recorded roots, and without a library
    // there are none. Checked before the library is opened, which would
    // otherwise leave an empty file behind. `prune` already returned above.
    if let Some(Command::Scan { ref dirs }) = cli.command {
        if dirs.is_empty() && !db_path.try_exists()? {
            eprintln!("{NO_SCAN_DIRS}");
            return Ok(ExitCode::FAILURE);
        }
    }
    let mut conn = if scanning || db_path.try_exists()? {
        db::open(&db_path)?
    } else {
        db::open_memory()?
    };

    // Everything else opens the interface, with tracks chosen by the arguments.
    let start: Vec<Track> = match cli.command {
        Some(Command::Formats | Command::Devices) => unreachable!("handled above"),
        Some(Command::Scan { dirs }) => return cmd_scan(&mut conn, &dirs),
        // `roots add` is `scan`: recording a root without scanning it would
        // leave a root the library holds nothing for.
        Some(Command::Roots {
            op: Some(RootsOp::Add { dirs }),
        }) => return cmd_scan(&mut conn, &dirs),
        Some(Command::Roots {
            op: Some(RootsOp::Rm { dirs }),
        }) => return cmd_forget(&conn, &dirs),
        Some(Command::Roots { op: None }) => {
            for root in db::roots(&conn)? {
                outln!("{}", root.display());
            }
            return Ok(ExitCode::SUCCESS);
        }
        Some(Command::Prune { dirs }) => return cmd_prune(&conn, &dirs),
        Some(Command::Dedupe { apply, restore }) => return cmd_dedupe(&conn, apply, restore),
        Some(Command::Loops { op }) => return cmd_loops(&mut conn, op),
        Some(Command::Analyze {
            paths,
            force,
            report,
            json,
            jobs,
        }) => {
            let opts = analyze::Options {
                paths,
                force,
                report,
                json,
                jobs,
            };
            return analyze::run(&mut conn, opts);
        }
        Some(Command::Playlists) => {
            for p in db::query::playlists(&conn)? {
                outln!("{:<40} {:>4} tracks", p.name, p.len);
            }
            return Ok(ExitCode::SUCCESS);
        }
        Some(Command::Export { name, file, force }) => {
            return cmd_export(&conn, &name, file.as_deref(), force)
        }
        Some(Command::Import { files, name }) => return cmd_import(&mut conn, &files, name),
        Some(Command::Search { json, query }) => {
            let q = query.join(" ");
            if q.trim().is_empty() {
                return Err("search needs a query".into());
            }
            let hits = db::query::search(&conn, &q)?;
            if json {
                // `[]` for no matches, so a script can always parse the output.
                outln!("{}", tracks_json(&hits));
                return Ok(if hits.is_empty() {
                    ExitCode::FAILURE
                } else {
                    ExitCode::SUCCESS
                });
            }
            if hits.is_empty() {
                eprintln!("playr: nothing matches {q:?}");
                return Ok(ExitCode::FAILURE);
            }
            hits
        }
        Some(Command::Playlist { name }) => {
            let name = name.join(" ");
            let lists = db::query::playlists(&conn)?;
            let pl = db::query::find_playlist(&lists, name.trim())
                .ok_or_else(|| format!("no single playlist named {name:?}"))?;
            db::query::playlist_tracks(&conn, pl.id)?
        }
        None if cli.paths.is_empty() => Vec::new(),
        None => collect_paths(&conn, &cli.paths)?,
    };

    // crossterm opens /dev/tty when stdin is not a terminal, so only stdout
    // shows whether the interface can be seen. Checked before the device opens.
    if !std::io::stdout().is_terminal() {
        return Err("playr needs a terminal: stdout is not one".into());
    }
    let player = Player::new(config.settings.device.as_deref())?;

    // `ratatui::init` panics without a terminal; report it instead, since
    // running playr from a pipe or a service is an easy mistake to make.
    let mut terminal = ratatui::try_init().map_err(|e| format!("playr needs a terminal: {e}"))?;
    let mut app = ui::App::configured(conn, player, start, config);
    if let Some(why) = _instance.as_ref().and_then(|i| i.unlocked()) {
        app.notify(playr_app::message::Message::Unlocked(why.into()));
    }
    // crossterm drops colour under NO_COLOR (https://no-color.org) with an SGR
    // reset, which also clears the cursor row's reverse video, so playr drops it.
    app.set_colour(std::env::var_os("NO_COLOR").is_none_or(|v| v.is_empty()));
    ratatui::crossterm::style::force_color_output(true);
    // `:scan` creates the library here when there is none yet.
    app.set_library_path(db_path);
    // The terminal and the window gain media keys together, under the parity
    // rule in docs/dev/gui.md.
    app.attach_media();
    let result = app.run(&mut terminal);
    ratatui::restore();
    result?;
    Ok(ExitCode::SUCCESS)
}

/// Writes playlist `name` as M3U8 to `file`, or to stdout.
fn cmd_export(
    conn: &rusqlite::Connection,
    name: &str,
    file: Option<&std::path::Path>,
    force: bool,
) -> Result<ExitCode, Box<dyn std::error::Error>> {
    let lists = db::query::playlists(conn)?;
    let pl = db::query::find_playlist(&lists, name.trim())
        .ok_or_else(|| format!("no single playlist named {name:?}"))?;
    let tracks = db::query::playlist_tracks(conn, pl.id)?;
    let (text, left_out) = m3u::write(&pl.name, &tracks);
    if left_out > 0 {
        eprintln!("playr: {left_out} tracks left out: their paths hold a line break");
    }
    match file {
        None => out!("{text}"),
        Some(file) => {
            // Not `write`, which would replace a file the user may not mean to lose.
            let mut out = std::fs::OpenOptions::new();
            match force {
                true => out.write(true).create(true).truncate(true),
                false => out.write(true).create_new(true),
            };
            let mut out = out.open(file).map_err(|e| match e.kind() {
                std::io::ErrorKind::AlreadyExists => {
                    format!("{} exists; --force replaces it", file.display())
                }
                _ => format!("{}: {e}", file.display()),
            })?;
            std::io::Write::write_all(&mut out, text.as_bytes())
                .map_err(|e| format!("{}: {e}", file.display()))?;
        }
    }
    Ok(ExitCode::SUCCESS)
}

/// Saves each M3U file as a playlist. A name already taken is refused, so
/// no playlist is replaced. Fails if any file is not saved.
fn cmd_import(
    conn: &mut rusqlite::Connection,
    files: &[PathBuf],
    name: Option<String>,
) -> Result<ExitCode, Box<dyn std::error::Error>> {
    if name.is_some() && files.len() > 1 {
        return Err("--name names one playlist; import one file with it".into());
    }
    let mut failed = false;
    for file in files {
        let shown = file.display();
        let text = match std::fs::read(file) {
            // An `.m3u` may be in a legacy encoding; its paths read as best they can.
            Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
            Err(e) => {
                eprintln!("playr: {shown}: {e}");
                failed = true;
                continue;
            }
        };
        let dir = file.parent().unwrap_or(std::path::Path::new("."));
        let (tracks, missing) = m3u::resolve(conn, &m3u::paths(&text, dir))?;
        let stem = file.file_stem().map(|s| s.to_string_lossy().into_owned());
        let Some(title) = name.clone().or_else(|| m3u::name(&text)).or(stem) else {
            eprintln!("playr: {shown}: no name; give one with --name");
            failed = true;
            continue;
        };
        let lists = db::query::playlists(conn)?;
        if lists.iter().any(|p| p.name == title) {
            eprintln!("playr: {shown}: a playlist named {title:?} exists; --name gives another");
            failed = true;
            continue;
        }
        if tracks.is_empty() {
            eprintln!(
                "playr: {shown}: none of its {} tracks is in the library",
                missing.len()
            );
            failed = true;
            continue;
        }
        let ids: Vec<i64> = tracks.iter().map(|t| t.id).collect();
        db::query::save_playlist(conn, &title, &ids)?;
        outln!("saved {title:?}, {} tracks", ids.len());
        if !missing.is_empty() {
            outln!("  {} not in the library, left out:", missing.len());
            for path in &missing {
                outln!("  {}", path.display());
            }
        }
    }
    Ok(if failed {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    })
}

/// `tracks` as a JSON array of objects, one field per library column, with
/// `null` for a tag the file lacks.
fn tracks_json(tracks: &[Track]) -> String {
    let rows: Vec<serde_json::Value> = tracks
        .iter()
        .map(|t| {
            serde_json::json!({
                "id": t.id,
                "path": t.path,
                "title": t.title,
                "artist": t.artist,
                "album": t.album,
                "album_artist": t.album_artist,
                "track_no": t.track_no,
                "disc_no": t.disc_no,
                "year": t.year,
                "genre": t.genre,
                "duration_ms": t.duration_ms,
                "sample_rate": t.sample_rate,
                "channels": t.channels,
                "bit_depth": t.bit_depth,
                "mtime": t.mtime,
                "size": t.size,
                "added_at": t.added_at,
                "played_at": t.played_at,
                "plays": t.plays,
            })
        })
        .collect();
    serde_json::Value::Array(rows).to_string()
}

/// Refusing a bare `playr scan`, from `run` before the library is opened and
/// from `cmd_scan` once it is.
const NO_SCAN_DIRS: &str = "playr: no directories to scan; give one, as `playr scan DIR`";

fn cmd_scan(
    conn: &mut rusqlite::Connection,
    dirs: &[PathBuf],
) -> Result<ExitCode, Box<dyn std::error::Error>> {
    let recorded;
    let dirs = if dirs.is_empty() {
        recorded = db::roots(conn)?;
        if recorded.is_empty() {
            eprintln!("{NO_SCAN_DIRS}");
            return Ok(ExitCode::FAILURE);
        }
        recorded.as_slice()
    } else {
        dirs
    };
    let mut total = scan::ScanStats::default();
    let multi = dirs.len() > 1;
    let mut code = ExitCode::SUCCESS;
    for path in dirs {
        if !path.is_dir() {
            eprintln!("playr: not a directory: {}", path.display());
            code = ExitCode::FAILURE;
            continue;
        }
        outln!("scanning {}", path.display());
        let stats = scan::scan_dir(conn, path, |s, p| {
            // Overwrite one line rather than scrolling a wall of filenames.
            if s.seen % 25 == 0 {
                let name = p
                    .file_name()
                    .map(|n| n.to_string_lossy())
                    .unwrap_or_default();
                out!("\r  {} files, {} added  {:<40.40}", s.seen, s.added, name);
                use std::io::Write;
                let _ = std::io::stdout().flush();
            }
        })?;
        if stats.seen > 0 {
            db::add_root(conn, path)?;
        }
        outln!(
            "\r  {} files, {} added, {} unchanged, {} unreadable{:<20}",
            stats.seen,
            stats.added,
            stats.skipped,
            stats.failed,
            ""
        );
        total.seen += stats.seen;
        total.added += stats.added;
        total.skipped += stats.skipped;
        total.failed += stats.failed;
        let missing = db::missing_under(conn, path)?.len();
        if missing > 0 && db::empty_dir(path) {
            outln!("  {missing} tracks missing; {EMPTY_ROOT}");
        } else if missing > 0 {
            let path = path.display();
            outln!("  {missing} tracks missing; `playr prune {path}` removes them");
        }
    }
    if multi {
        outln!(
            "total: {} files, {} added, {} unchanged, {} unreadable",
            total.seen,
            total.added,
            total.skipped,
            total.failed
        );
    }
    let fixed = db::dedupe::fix_relative(conn)?;
    if fixed.merged + fixed.resolved > 0 {
        outln!(
            "  {} relative rows from playr 0.1.0 repaired",
            fixed.merged + fixed.resolved
        );
    }
    outln!("library now holds {} tracks", db::query::count(conn)?);
    // The interface can analyse as it scans, with `analyze_on_scan`; here the
    // settings are not read, so say what is waiting instead.
    let waiting = playr_core::analysis::pending(conn, &db::query::all(conn)?)?.len();
    if waiting > 0 {
        outln!("  {waiting} tracks not analysed; `playr analyze` measures them");
    }
    Ok(code)
}

fn cmd_prune(
    conn: &rusqlite::Connection,
    dirs: &[PathBuf],
) -> Result<ExitCode, Box<dyn std::error::Error>> {
    let recorded;
    let dirs = if dirs.is_empty() {
        recorded = db::roots(conn)?;
        if recorded.is_empty() {
            eprintln!("playr: no directories to prune; give one, or scan one first");
            return Ok(ExitCode::FAILURE);
        }
        recorded.as_slice()
    } else {
        dirs
    };
    let mut code = ExitCode::SUCCESS;
    for path in dirs {
        if !path.is_dir() {
            eprintln!("playr: not a directory: {}", path.display());
            code = ExitCode::FAILURE;
            continue;
        }
        if db::empty_dir(path) {
            outln!("pruning {}: {EMPTY_ROOT}", path.display());
            continue;
        }
        let pruned = db::prune_missing(conn, path)?;
        outln!(
            "pruning {}: removed {} tracks and {} marks of missing files",
            path.display(),
            pruned.tracks,
            pruned.marks
        );
    }
    outln!("library now holds {} tracks", db::query::count(conn)?);
    Ok(code)
}

/// Lists byte-identical copies, or with `apply` drops all but one of each.
fn cmd_dedupe(
    conn: &rusqlite::Connection,
    apply: bool,
    restore: bool,
) -> Result<ExitCode, Box<dyn std::error::Error>> {
    use db::dedupe;
    if restore {
        let n = dedupe::restore(conn)?;
        outln!("{n} copies will be added by the next scan");
        return Ok(ExitCode::SUCCESS);
    }
    let groups = dedupe::identical(conn)?;
    for g in &groups {
        outln!("keep {}", g.keep.path);
        for t in &g.drop {
            outln!("  drop {}", t.path);
        }
    }
    let copies: usize = groups.iter().map(|g| g.drop.len()).sum();
    if apply {
        let n = dedupe::apply(conn, &groups)?;
        outln!("removed {n} copies; files are untouched");
        outln!("library now holds {} tracks", db::query::count(conn)?);
    } else if copies > 0 {
        outln!("{copies} copies; `playr dedupe --apply` removes them from the library");
    } else {
        outln!("no identical copies");
    }
    Ok(ExitCode::SUCCESS)
}

/// Why a directory that reads empty is not pruned.
const EMPTY_ROOT: &str =
    "it reads empty, as an unmounted drive does, so nothing under it is pruned";

/// `playr loops`: the loop library's directories.
fn cmd_loops(
    conn: &mut rusqlite::Connection,
    op: LoopsOp,
) -> Result<ExitCode, Box<dyn std::error::Error>> {
    use db::loops as lib;
    let recorded = |conn: &rusqlite::Connection, dirs: Vec<PathBuf>| match dirs.is_empty() {
        true => lib::roots(conn),
        false => Ok(dirs),
    };
    let mut code = ExitCode::SUCCESS;
    match op {
        LoopsOp::Roots => {
            for root in lib::roots(conn)? {
                outln!("{}", root.display());
            }
            return Ok(code);
        }
        LoopsOp::Scan { dirs, move_tracks } => {
            let dirs = recorded(conn, dirs)?;
            if dirs.is_empty() {
                eprintln!("playr: no loop directories recorded; give one: playr loops scan DIR");
                return Ok(ExitCode::FAILURE);
            }
            for path in &dirs {
                if !path.is_dir() {
                    eprintln!("playr: not a directory: {}", path.display());
                    code = ExitCode::FAILURE;
                    continue;
                }
                outln!("scanning loops in {}", path.display());
                let stats = playr_core::loops::scan_dir(conn, path, move_tracks, |s| {
                    if s.seen % 25 == 0 {
                        out!("\r  {} files, {} added", s.seen, s.added);
                        use std::io::Write;
                        let _ = std::io::stdout().flush();
                    }
                });
                let stats = match stats {
                    Ok(s) => s,
                    Err(e) => {
                        eprintln!("playr: not scanning {}: {e}", path.display());
                        code = ExitCode::FAILURE;
                        continue;
                    }
                };
                let s = stats.scan;
                outln!(
                    "\r  {} files, {} added, {} unchanged, {} one-shots left out, {} unreadable{:<10}",
                    s.seen, s.added, s.skipped, stats.one_shots, s.failed, ""
                );
                if stats.moved > 0 {
                    outln!("  {} tracks taken out of the audio library", stats.moved);
                }
                let missing = lib::missing_under(conn, path)?.len();
                if missing > 0 {
                    let path = path.display();
                    outln!("  {missing} loops missing; `playr loops prune {path}` removes them");
                }
            }
        }
        LoopsOp::Rm { dirs } => {
            for path in &dirs {
                match lib::forget_root(conn, path)? {
                    Some(n) => outln!("forgot {}: removed {n} loops", path.display()),
                    None => {
                        eprintln!("playr: not a loop directory: {}", path.display());
                        code = ExitCode::FAILURE;
                    }
                }
            }
        }
        LoopsOp::Prune { dirs } => {
            for path in &recorded(conn, dirs)? {
                if !path.is_dir() {
                    eprintln!("playr: not a directory: {}", path.display());
                    code = ExitCode::FAILURE;
                    continue;
                }
                if db::empty_dir(path) {
                    outln!("pruning {}: {EMPTY_ROOT}", path.display());
                    continue;
                }
                let n = playr_core::loops::prune_missing(conn, path)?;
                outln!(
                    "pruning {}: removed {n} loops of missing files",
                    path.display()
                );
            }
        }
    }
    outln!("loop library now holds {} loops", lib::count(conn)?);
    Ok(code)
}

/// Forgets each root named, with the tracks and marks under it. A path that
/// is not a root is reported and the rest still run.
fn cmd_forget(
    conn: &rusqlite::Connection,
    dirs: &[PathBuf],
) -> Result<ExitCode, Box<dyn std::error::Error>> {
    let mut code = ExitCode::SUCCESS;
    for path in dirs {
        match db::forget_root(conn, path)? {
            Some(removed) => outln!(
                "forgot {}: removed {} tracks and {} marks",
                path.display(),
                removed.tracks,
                removed.marks
            ),
            None => {
                eprintln!(
                    "playr: not one of the library's directories: {}",
                    path.display()
                );
                code = ExitCode::FAILURE;
            }
        }
    }
    outln!("library now holds {} tracks", db::query::count(conn)?);
    Ok(code)
}

/// The tracks the paths on the command line name, with each problem reported.
fn collect_paths(
    conn: &rusqlite::Connection,
    paths: &[PathBuf],
) -> Result<Vec<Track>, Box<dyn std::error::Error>> {
    let found = scan::playable(paths, |key| db::query::by_path(conn, key).ok().flatten());
    for problem in &found.problems {
        eprintln!("playr: {problem}");
    }
    if found.tracks.is_empty() {
        return Err("nothing playable in those paths".into());
    }
    Ok(found.tracks)
}

fn print_formats() {
    let opus = cfg!(feature = "opus");
    outln!("containers: WAV, AIFF, CAF, ISO/MP4 (m4a), MKV/WebM, OGG, FLAC, ADTS");
    out!("codecs:     FLAC, ALAC, MP1/MP2/MP3, AAC-LC, Vorbis, PCM, ADPCM");
    outln!("{}", if opus { ", Opus" } else { "" });
    outln!();
    if opus {
        outln!("Opus is decoded by playr itself, in OGG and WebM; Symphonia 0.6");
        outln!("demuxes it but ships no decoder. Mono to 7.1.");
    } else {
        outln!("Opus is NOT in this build. It needs libopus, which needs cmake,");
        outln!("so it is opt-in. To add it:");
        outln!();
        outln!("    cargo build --release --features opus");
    }
    outln!();
    out!("not decodable: ");
    if !opus {
        out!("Opus, ");
    }
    outln!("WavPack, WMA, Musepack, APE, DSD, TTA, TAK.");
    outln!("playr reports such files and moves to the next track.");
}

/// One output device a line, its ID then its name, with the one `want`
/// names marked `>` and the default `*`.
fn print_devices(want: Option<&str>) -> Result<(), Box<dyn std::error::Error>> {
    use playr_core::audio::output;
    let mut devices = output::devices()?;
    // A device that is not there is reported after the list, which is how to
    // pick another.
    let (used, missing) = match output::device(want) {
        Ok(d) => (
            output::info(&d).map(|i| output::place(&mut devices, i)),
            None,
        ),
        Err(e) => (None, Some(e)),
    };
    let width = devices.iter().map(|d| d.id.len()).max().unwrap_or(0);
    for (i, d) in devices.iter().enumerate() {
        let to = if used == Some(i) { '>' } else { ' ' };
        let default = if d.default { '*' } else { ' ' };
        outln!("{to}{default} {:<width$}  {}", d.id, d.name);
    }
    match missing {
        // Not its `Display`, which lists the IDs again.
        Some(output::OutputError::NotFound { want, .. }) => {
            eprintln!("playr: warning: no output device {want}, so playr will not play")
        }
        Some(e) => eprintln!("playr: warning: {e}"),
        None => {}
    }
    Ok(())
}
