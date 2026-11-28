//! Hand-rolled CLI argument parser for `gpu-observer-record` (zero external dependencies).

use std::path::PathBuf;
use std::time::Duration;

use observer_core::{ObserverMode, is_valid_slot};

/// Register-polling mode accepted on the command line.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum RecordMode {
    #[default]
    Auto,
    ForceOn,
}

impl RecordMode {
    pub fn as_str(self) -> &'static str {
        match self {
            RecordMode::Auto => "auto",
            RecordMode::ForceOn => "force-on",
        }
    }

    pub fn to_observer_mode(self) -> ObserverMode {
        match self {
            RecordMode::Auto => ObserverMode::Auto,
            RecordMode::ForceOn => ObserverMode::ForceOn,
        }
    }

    fn parse(value: &str) -> Result<Self, String> {
        match value {
            "auto" => Ok(RecordMode::Auto),
            "force-on" => Ok(RecordMode::ForceOn),
            other => Err(format!(
                "invalid --mode '{other}' (expected 'auto' or 'force-on')"
            )),
        }
    }
}

/// Validated recorder configuration parsed from command-line arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    pub out: PathBuf,
    pub duration: Option<Duration>,
    pub mode: RecordMode,
    pub slot: Option<String>,
    pub pid_file: Option<PathBuf>,
}

/// Top-level CLI outcome.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CliAction {
    Help,
    Version,
    Run(Config),
}

pub fn usage() -> &'static str {
    "Usage: gpu-observer-record --out FILE.csv [--duration SECONDS] [--mode auto|force-on] [--slot PCI] [--pid-file FILE]\n\
     \n\
     Options:\n\
       --out FILE.csv        Destination CSV path (fails if file already exists)\n\
       --duration SECONDS    Stop cleanly after SECONDS (positive number, optional)\n\
       --mode auto|force-on  Register polling mode (default: auto)\n\
       --slot PCI            Target PCI slot, e.g. 0000:03:00.0 (default: discrete GFX12 card)\n\
       --pid-file FILE       Write recorder PID here while running; removed on exit\n\
       -h, --help            Print this help message\n\
       -V, --version         Print version"
}

fn take_value<I>(flag: &str, inline: Option<&str>, iter: &mut I) -> Result<String, String>
where
    I: Iterator<Item = String>,
{
    if let Some(v) = inline {
        return Ok(v.to_string());
    }
    iter.next()
        .ok_or_else(|| format!("missing value for {flag}"))
}

fn parse_duration(raw: &str) -> Result<Duration, String> {
    let secs: f64 = raw
        .parse()
        .map_err(|_| format!("invalid --duration '{raw}' (expected positive number of seconds)"))?;
    if !secs.is_finite() || secs <= 0.0 {
        return Err(format!(
            "invalid --duration '{raw}' (must be a finite number greater than 0)"
        ));
    }
    Duration::try_from_secs_f64(secs)
        .map_err(|_| format!("invalid --duration '{raw}' (value out of range)"))
}

/// Parses command-line arguments (excluding `argv[0]`).
pub fn parse_args<I>(args: I) -> Result<CliAction, String>
where
    I: IntoIterator<Item = String>,
{
    let mut iter = args.into_iter();
    let mut out: Option<PathBuf> = None;
    let mut duration: Option<Duration> = None;
    let mut mode: Option<RecordMode> = None;
    let mut slot: Option<String> = None;
    let mut pid_file: Option<PathBuf> = None;

    while let Some(arg) = iter.next() {
        if arg == "-h" || arg == "--help" {
            return Ok(CliAction::Help);
        }
        if arg == "-V" || arg == "--version" {
            return Ok(CliAction::Version);
        }

        let (flag, inline) = match arg.split_once('=') {
            Some((k, v)) if k.starts_with("--") => (k, Some(v)),
            _ => (arg.as_str(), None),
        };

        match flag {
            "--out" => {
                if out.is_some() {
                    return Err("duplicate --out option".to_string());
                }
                let val = take_value("--out", inline, &mut iter)?;
                if val.is_empty() {
                    return Err("--out path cannot be empty".to_string());
                }
                out = Some(PathBuf::from(val));
            }
            "--duration" => {
                if duration.is_some() {
                    return Err("duplicate --duration option".to_string());
                }
                let val = take_value("--duration", inline, &mut iter)?;
                duration = Some(parse_duration(&val)?);
            }
            "--mode" => {
                if mode.is_some() {
                    return Err("duplicate --mode option".to_string());
                }
                let val = take_value("--mode", inline, &mut iter)?;
                mode = Some(RecordMode::parse(&val)?);
            }
            "--slot" => {
                if slot.is_some() {
                    return Err("duplicate --slot option".to_string());
                }
                let val = take_value("--slot", inline, &mut iter)?;
                if !is_valid_slot(&val) {
                    return Err(format!("invalid --slot '{val}'"));
                }
                slot = Some(val);
            }
            "--pid-file" => {
                if pid_file.is_some() {
                    return Err("duplicate --pid-file option".to_string());
                }
                let val = take_value("--pid-file", inline, &mut iter)?;
                if val.is_empty() {
                    return Err("--pid-file path cannot be empty".to_string());
                }
                pid_file = Some(PathBuf::from(val));
            }
            other if other.starts_with('-') => {
                return Err(format!("unknown option '{other}'"));
            }
            other => {
                return Err(format!("unexpected argument '{other}'"));
            }
        }
    }

    let out = out.ok_or_else(|| "missing required --out FILE.csv".to_string())?;
    Ok(CliAction::Run(Config {
        out,
        duration,
        mode: mode.unwrap_or_default(),
        slot,
        pid_file,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn parses_minimal_required_args() {
        let action = parse_args(args(&["--out", "run.csv"])).unwrap();
        assert_eq!(
            action,
            CliAction::Run(Config {
                out: PathBuf::from("run.csv"),
                duration: None,
                mode: RecordMode::Auto,
                slot: None,
                pid_file: None,
            })
        );
    }

    #[test]
    fn parses_all_options_in_separate_and_equals_forms() {
        let action = parse_args(args(&[
            "--out=/tmp/test.csv",
            "--duration",
            "10.5",
            "--mode=force-on",
            "--slot",
            "0000:03:00.0",
            "--pid-file=/run/rec.pid",
        ]))
        .unwrap();
        assert_eq!(
            action,
            CliAction::Run(Config {
                out: PathBuf::from("/tmp/test.csv"),
                duration: Some(Duration::from_millis(10_500)),
                mode: RecordMode::ForceOn,
                slot: Some("0000:03:00.0".to_string()),
                pid_file: Some(PathBuf::from("/run/rec.pid")),
            })
        );
    }

    #[test]
    fn supports_help_and_version() {
        assert_eq!(parse_args(args(&["--help"])).unwrap(), CliAction::Help);
        assert_eq!(parse_args(args(&["-h"])).unwrap(), CliAction::Help);
        assert_eq!(
            parse_args(args(&["--version"])).unwrap(),
            CliAction::Version
        );
        assert_eq!(parse_args(args(&["-V"])).unwrap(), CliAction::Version);
    }

    #[test]
    fn rejects_missing_out_and_invalid_values() {
        assert!(parse_args(args(&[])).is_err());
        assert!(parse_args(args(&["--out", ""])).is_err());
        assert!(parse_args(args(&["--out", "a.csv", "--duration", "0"])).is_err());
        assert!(parse_args(args(&["--out", "a.csv", "--duration", "-2"])).is_err());
        assert!(parse_args(args(&["--out", "a.csv", "--duration", "NaN"])).is_err());
        assert!(parse_args(args(&["--out", "a.csv", "--duration", "inf"])).is_err());
        assert!(parse_args(args(&["--out", "a.csv", "--duration", "abc"])).is_err());
        assert!(parse_args(args(&["--out", "a.csv", "--mode", "off"])).is_err());
        assert!(parse_args(args(&["--out", "a.csv", "--mode", "fast"])).is_err());
        assert!(parse_args(args(&["--out", "a.csv", "--slot", "../bad"])).is_err());
        assert!(parse_args(args(&["--out", "a.csv", "--pid-file", ""])).is_err());
        assert!(parse_args(args(&["--out", "a.csv", "--bogus"])).is_err());
        assert!(parse_args(args(&["--out", "a.csv", "extra"])).is_err());
        assert!(parse_args(args(&["--out", "a.csv", "--out", "b.csv"])).is_err());
        assert!(parse_args(args(&["--out"])).is_err());
    }
}
