#[cfg(all(target_os = "macos", not(target_arch = "aarch64")))]
compile_error!("Studio supports macOS on Apple Silicon only.");

use clap::{Parser, Subcommand};
use serde::Serialize;
use serde_json::json;
use std::{
    fs,
    io::{self, Read, Write},
    path::{Path, PathBuf},
    process::ExitCode,
};
use studio_analysis::{DATA_SHA256, ENGINE, METHOD, Report, analyze};
use studio_formats::{Draft, export_pvpoke, import_pvpoke};
use studio_library::{Library, MAX_PROJECT_BYTES};

#[derive(Parser)]
#[command(
    name = "pvprank-studio",
    version,
    about = "Test custom Pokémon GO PvP formats locally. Use - to read JSON from stdin."
)]
struct Cli {
    #[command(subcommand)]
    command: Operation,
}

#[derive(Subcommand)]
enum Operation {
    /// Rank a draft. Include the raw, rank-ordered matrix with --matrix.
    Analyze {
        file: PathBuf,
        #[arg(long)]
        matrix: bool,
    },
    /// Compare the same diagnostics across two drafts.
    Compare { original: PathBuf, revised: PathBuf },
    /// Search for rule edits that meet all three experimental balance targets.
    Optimize { file: PathBuf },
    /// Convert supported PvPoke Custom Rankings settings into a Studio draft.
    ImportPvpoke {
        file: PathBuf,
        #[arg(long)]
        save: bool,
    },
    /// List the public PvPRank format catalog.
    Published,
    /// Check the rules and preview a PvPRank draft offline.
    PreparePvprank { file: PathBuf },
    /// Read a PvPRank JSON file or a public link or slug.
    ImportPvprank {
        #[arg(required_unless_present = "published", conflicts_with = "published")]
        file: Option<PathBuf>,
        #[arg(long)]
        published: Option<String>,
        #[arg(long)]
        save: bool,
    },
    /// Write PvPoke settings for a compatible Studio draft.
    ExportPvpoke { file: PathBuf },
    /// Explain whether a form ID can enter the cup.
    Explain { file: PathBuf, id: String },
    /// Check six comma-separated form IDs and an optional selection of three.
    CheckRoster {
        file: PathBuf,
        #[arg(long, value_delimiter = ',', required = true)]
        roster: Vec<String>,
        #[arg(long, value_delimiter = ',')]
        selected: Vec<String>,
    },
    /// List bundled cups, or write the draft for one cup ID.
    Community { id: Option<String> },
    /// Write CSV, Markdown, a search preview or license notices.
    Export {
        #[arg(value_parser = ["rankings", "matrix", "rulesheet", "report", "search", "licenses"])]
        kind: String,
        file: PathBuf,
    },
    /// Write the project with this revision selected, including all branches.
    ExportProject { id: String },
    /// Verify and copy a portable project into the library.
    ImportProject { file: PathBuf },
    /// Add a draft to desktop history, optionally as a branch.
    Save {
        file: PathBuf,
        #[arg(long)]
        parent: Option<String>,
    },
    /// List revisions, or write one draft by ID.
    History { id: Option<String> },
}

fn read(path: &Path) -> Result<String, String> {
    let input: Box<dyn Read> = if path == Path::new("-") {
        Box::new(io::stdin())
    } else {
        Box::new(fs::File::open(path).map_err(|e| format!("{}: {e}", path.display()))?)
    };
    let mut text = String::new();
    input
        .take(MAX_PROJECT_BYTES as u64 + 1)
        .read_to_string(&mut text)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    if text.len() > MAX_PROJECT_BYTES {
        return Err(format!("Input exceeds {MAX_PROJECT_BYTES} bytes."));
    }
    Ok(text)
}

fn write_text(text: &str) -> Result<(), String> {
    io::stdout()
        .lock()
        .write_all(text.as_bytes())
        .map_err(|e| e.to_string())
}

fn draft(path: &Path) -> Result<Draft, String> {
    serde_json::from_str(&read(path)?).map_err(|e| format!("{}: {e}", path.display()))
}

fn write(data: &impl Serialize) -> Result<(), String> {
    let mut stdout = io::BufWriter::new(io::stdout().lock());
    serde_json::to_writer(&mut stdout, data).map_err(|e| e.to_string())?;
    writeln!(stdout)
        .and_then(|_| stdout.flush())
        .map_err(|e| e.to_string())
}

fn summary(draft: &Draft, r: &Report) -> serde_json::Value {
    json!({"draft":draft,"forms":r.rows.len(),"hardPairFraction":r.hard_pairs as f64/r.pairs as f64,
        "cycleExposure":r.cycle_exposure,"cycleCount":r.cycle_count,"highestPressure":r.threats[0]})
}

fn run(command: Operation) -> Result<(), String> {
    let source = json!({"engine":ENGINE,"dataSha256":DATA_SHA256,"method":METHOD});
    match command {
        Operation::Analyze { file, matrix } => {
            let draft = draft(&file)?;
            let mut report = analyze(&draft)?;
            if !matrix {
                report.matrix.clear();
            }
            #[derive(Serialize)]
            struct Output {
                source: serde_json::Value,
                draft: Draft,
                report: Report,
            }
            write(&Output {
                source,
                draft,
                report,
            })
        }
        Operation::Compare { original, revised } => {
            let a = draft(&original)?;
            let b = draft(&revised)?;
            let left = analyze(&a)?;
            let right = analyze(&b)?;
            let changes = studio_analysis::compare(&left, &right);
            write(
                &json!({"source":source,"original":summary(&a,&left),"revised":summary(&b,&right),"changes":changes}),
            )
        }
        Operation::Optimize { file } => {
            let draft = draft(&file)?;
            let (report, search) = studio_optimizer::optimize_with_report(&draft)?;
            write(
                &json!({"source":source,"draft":draft,"balance":report.balance,
                "trials":search.trials,"stop":search.stop,"improved":search.improved,
                "backtracks":search.backtracks,"backtrackLimit":search.backtrack_limit,
                "originalSpecies":search.original_species}),
            )
        }
        Operation::PreparePvprank { file } => {
            write(&studio_formats::prepare_pvprank(&draft(&file)?)?)
        }
        Operation::Published => write(&studio_exchange::published()?),
        Operation::ImportPvprank {
            file,
            published,
            save,
        } => {
            let d = match (file, published) {
                (Some(file), None) => studio_formats::import_pvprank(&read(&file)?)?,
                (None, Some(link)) => studio_exchange::import_published(&link)?,
                _ => return Err("Provide a file or --published LINK.".into()),
            };
            imported(&d, save)
        }
        Operation::ImportPvpoke { file, save } => imported(&import_pvpoke(&read(&file)?)?, save),
        Operation::ExportPvpoke { file } => {
            let json = export_pvpoke(&draft(&file)?)?;
            writeln!(io::stdout().lock(), "{json}").map_err(|e| e.to_string())
        }
        Operation::Explain { file, id } => write(&studio_formats::explain(&draft(&file)?, &id)?),
        Operation::CheckRoster {
            file,
            roster,
            selected,
        } => write(&studio_formats::check_roster(
            &draft(&file)?,
            &roster,
            &selected,
        )?),
        Operation::Community { id } => {
            let cups = studio_exchange::community()?;
            if let Some(id) = id {
                let cup = cups
                    .iter()
                    .find(|c| c.id == id)
                    .ok_or_else(|| format!("Unknown cup {id}."))?;
                write(&cup.draft)
            } else {
                write(&cups)
            }
        }
        Operation::Export { kind, file } => {
            write_text(&studio_exchange::export(&draft(&file)?, &kind, None)?)
        }
        Operation::ExportProject { id } => write_text(&Library::open()?.export_project(&id)?),
        Operation::ImportProject { file } => {
            let text = read(&file)?;
            write(&Library::open()?.import_project(&text)?)
        }
        Operation::Save { file, parent } => {
            write(&Library::open()?.save(&draft(&file)?, parent.as_deref())?)
        }
        Operation::History { id } => {
            let library = Library::open()?;
            if let Some(id) = id {
                write(&library.revision(&id)?.draft)
            } else {
                write(&library.history()?)
            }
        }
    }
}

fn main() -> ExitCode {
    match run(Cli::parse().command) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}

fn imported(draft: &Draft, save: bool) -> Result<(), String> {
    if save {
        let id = Library::open()?.save(draft, None)?;
        eprintln!("Saved local revision {id}.");
    }
    write(draft)
}
