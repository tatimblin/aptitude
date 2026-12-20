//! `aptitude flamegraph`: draw a pprof profile that `profile --pprof` wrote, or the diff of
//! two (`--base`), as an SVG flame graph (see [`crate::profile::flame`]). No repo or session
//! logs are read: the profiles carry everything, so two checkouts' profiles pair up here.

use std::path::PathBuf;

use crate::profile::flame;

/// Arguments of `aptitude flamegraph`.
#[derive(clap::Args, Debug, Clone)]
pub struct FlamegraphArgs {
    /// The profile to draw (a `--pprof` file; with --base, the "after" side)
    pub profile: PathBuf,

    /// Draw the diff against this profile (the "before" side, e.g. the base branch's)
    #[arg(long, value_name = "PROFILE")]
    pub base: Option<PathBuf>,

    /// Write the SVG here (default: stdout)
    #[arg(short, long, value_name = "FILE.svg")]
    pub output: Option<PathBuf>,

    /// Sample type to draw: tokens (default), or any other type in the profile
    #[arg(long, value_name = "TYPE", default_value = "tokens")]
    pub sample: String,

    /// Image width in px
    #[arg(long, value_name = "PX", default_value_t = flame::DEFAULT_WIDTH)]
    pub width: u32,

    /// Title (default: the `task` label, else the test, else `<repo>: steering`)
    #[arg(long, value_name = "TEXT")]
    pub title: Option<String>,

    /// With --base: the two sides' names, BASE,NEW (default: the `variant` label or the
    /// first label whose value differs, else base,new)
    #[arg(long, value_name = "BASE,NEW", requires = "base")]
    pub names: Option<String>,

    /// With --base: draw every box, from the root (by default a box with nothing changed
    /// below it draws no children, and the graph starts at the frame holding every change
    /// when that is under a quarter of the whole)
    #[arg(long, requires = "base")]
    pub full: bool,
}

fn read(p: &std::path::Path) -> anyhow::Result<flame::Pprof> {
    let bytes = std::fs::read(p).map_err(|e| anyhow::anyhow!("{}: {e}", p.display()))?;
    flame::decode(&bytes).map_err(|e| anyhow::anyhow!("{}: {e}", p.display()))
}

/// Run `aptitude flamegraph`; returns the exit code.
pub fn run(args: &FlamegraphArgs) -> anyhow::Result<i32> {
    let names = match &args.names {
        Some(n) => {
            let (a, b) = n
                .split_once(',')
                .filter(|(a, b)| !a.trim().is_empty() && !b.trim().is_empty())
                .ok_or_else(|| anyhow::anyhow!("--names {n}: expected BASE,NEW"))?;
            Some((a.trim().to_string(), b.trim().to_string()))
        }
        None => None,
    };
    let opts = flame::Opts { sample: args.sample.clone(), width: args.width, title: args.title.clone(), names, full: args.full };
    let new = read(&args.profile)?;
    let base = args.base.as_deref().map(read).transpose()?;
    let svg = flame::render(base.as_ref(), &new, &opts)?;
    match &args.output {
        Some(out) => {
            std::fs::write(out, svg)?;
            eprintln!("wrote {}", out.display());
        }
        None => print!("{svg}"),
    }
    Ok(0)
}
