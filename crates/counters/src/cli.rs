//! Command-line argument parsing for `gpu-counters`.

use std::path::PathBuf;

use crate::ioctl::{GRBM_BROADCAST, Regs2IocDataV2};
use crate::protocol::DEFAULT_SOCKET_PATH;

pub const DEFAULT_WINDOW_MS: u32 = 100;
pub const MIN_WINDOW_MS: u32 = 10;
pub const MAX_WINDOW_MS: u32 = 10_000;
pub const DEFAULT_TTL_MIN: u32 = 15;
pub const MAX_TTL_MIN: u32 = 15;

/// Bank selection for a single register read or write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GrbmSelection {
    /// Do not switch `GRBM_GFX_INDEX` (`use_grbm = 0`).
    None,
    /// Switch `GRBM_GFX_INDEX` (`use_grbm = 1`) via `SET_STATE_V2`.
    Bank { se: u32, sh: u32, inst: u32 },
}

impl GrbmSelection {
    pub fn to_iocdata(self) -> Regs2IocDataV2 {
        match self {
            Self::None => Regs2IocDataV2::global(),
            Self::Bank { se, sh, inst } => Regs2IocDataV2::with_grbm(se, sh, inst),
        }
    }

    pub fn display_bank(self) -> String {
        match self {
            Self::None => "global".to_string(),
            Self::Bank { se, sh, inst } => format!(
                "se={} sh={} inst={}",
                fmt_axis(se),
                fmt_axis(sh),
                fmt_axis(inst)
            ),
        }
    }
}

pub fn fmt_axis(v: u32) -> String {
    if v == GRBM_BROADCAST {
        "all".to_string()
    } else {
        v.to_string()
    }
}

/// Action for the `gfxoff` subcommand.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GfxOffAction {
    Hold,
    Release,
    Status,
}

/// Parsed command to execute.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    Read {
        byte_offset: u32,
        grbm: GrbmSelection,
    },
    ReadAllInstances {
        byte_offset: u32,
        se_count: u32,
        sh_count: u32,
        inst_count: u32,
        pair_u64: bool,
    },
    Write {
        byte_offset: u32,
        value: u32,
        grbm: GrbmSelection,
        i_know: bool,
    },
    GfxOff {
        action: GfxOffAction,
    },
    Serve {
        window_ms: u32,
        ttl_min: u32,
        group: Option<String>,
    },
    Watch {
        socket_path: PathBuf,
        count: Option<u64>,
        raw: bool,
    },
}

/// Full parsed CLI invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CliArgs {
    pub slot: Option<String>,
    pub command: Command,
}

/// Validates a canonical PCI slot string (`DDDD:BB:DD.F`, lowercase hex).
pub fn is_valid_pci_slot(slot: &str) -> bool {
    let bytes = slot.as_bytes();
    if bytes.len() != 12 {
        return false;
    }
    let hex_positions = [0, 1, 2, 3, 5, 6, 8, 9, 11];
    bytes[4] == b':'
        && bytes[7] == b':'
        && bytes[10] == b'.'
        && hex_positions
            .into_iter()
            .all(|i| bytes[i].is_ascii_hexdigit())
}

/// Parses a `u32` written either in `0x...`/`0X...` hex or base-10 decimal.
pub fn parse_u32(raw: &str) -> Result<u32, String> {
    if let Some(hex) = raw.strip_prefix("0x").or_else(|| raw.strip_prefix("0X")) {
        u32::from_str_radix(hex, 16).map_err(|_| format!("invalid hex u32: {raw}"))
    } else {
        raw.parse::<u32>()
            .map_err(|_| format!("invalid decimal u32: {raw}"))
    }
}

fn parse_axis(raw: &str, flag: &str) -> Result<u32, String> {
    if raw.eq_ignore_ascii_case("all") || raw.eq_ignore_ascii_case("broadcast") {
        Ok(GRBM_BROADCAST)
    } else {
        parse_u32(raw).map_err(|_| format!("invalid value for {flag}: {raw}"))
    }
}

fn parse_grbm_triplet(raw: &str) -> Result<(u32, u32, u32), String> {
    let parts: Vec<&str> = raw.split(':').collect();
    if parts.len() != 3 {
        return Err(format!(
            "invalid --grbm triplet '{raw}' (expected SE:SH:INST, e.g. all:all:0 or 0:all:1)"
        ));
    }
    Ok((
        parse_axis(parts[0], "--grbm(se)")?,
        parse_axis(parts[1], "--grbm(sh)")?,
        parse_axis(parts[2], "--grbm(inst)")?,
    ))
}

pub const USAGE: &str = "\
Usage:
  gpu-counters serve --slot <DDDD:BB:DD.F> [--window-ms 100] [--ttl-min 15] [--group NAME]
  gpu-counters watch [--socket /run/gpu-counters/gpu-counters.sock] [--count N] [--raw]
  gpu-counters --slot <DDDD:BB:DD.F> read <byteoff> [--se N] [--sh N] [--inst N] [--grbm [SE:SH:INST]]
  gpu-counters --slot <DDDD:BB:DD.F> read-all-instances <byteoff> --se-count N --inst-count N [--sh-count N] [--u64]
  gpu-counters --slot <DDDD:BB:DD.F> write <byteoff> <value> --i-know [--grbm [SE:SH:INST]] [--se N] [--sh N] [--inst N]
  gpu-counters --slot <DDDD:BB:DD.F> gfxoff <hold|release|status>

Notes:
  - --slot may be passed before or after the subcommand (e.g. --slot 0000:03:00.0).
  - <byteoff> and <value> accept 0x... hex or decimal; only compiled-in GFX12 offsets are allowed.
  - For read-all-instances, --se-count 0 broadcasts SE (global blocks like GL2C / GC_EA_CPWD).";

/// Parses argv (without argv[0]).
pub fn parse_args<I, S>(args: I) -> Result<CliArgs, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let raw: Vec<String> = args.into_iter().map(|s| s.as_ref().to_string()).collect();
    if raw.is_empty() || raw.iter().any(|a| a == "-h" || a == "--help") {
        return Err(USAGE.to_string());
    }

    // Extract --slot from anywhere in argv so callers can place it before or after the subcommand.
    let mut slot: Option<String> = None;
    let mut rest: Vec<String> = Vec::with_capacity(raw.len());
    let mut i = 0;
    while i < raw.len() {
        if raw[i] == "--slot" {
            let val = raw.get(i + 1).ok_or_else(|| {
                "--slot requires a PCI slot value (e.g. 0000:03:00.0)".to_string()
            })?;
            if slot.is_some() {
                return Err("--slot specified more than once".to_string());
            }
            slot = Some(val.clone());
            i += 2;
        } else if let Some(val) = raw[i].strip_prefix("--slot=") {
            if slot.is_some() {
                return Err("--slot specified more than once".to_string());
            }
            slot = Some(val.to_string());
            i += 1;
        } else {
            rest.push(raw[i].clone());
            i += 1;
        }
    }

    let sub = rest
        .first()
        .ok_or_else(|| format!("missing subcommand\n\n{USAGE}"))?
        .as_str();
    let sub_args = &rest[1..];

    let needs_slot = sub != "watch";
    if let Some(ref s) = slot {
        if !is_valid_pci_slot(s) {
            return Err(format!(
                "invalid PCI slot '{s}' (expected DDDD:BB:DD.F, e.g. 0000:03:00.0)"
            ));
        }
    } else if needs_slot {
        return Err("missing required --slot <DDDD:BB:DD.F> (e.g. 0000:03:00.0)".to_string());
    }

    let command = match sub {
        "read" => parse_read(sub_args)?,
        "read-all-instances" => parse_read_all(sub_args)?,
        "write" => parse_write(sub_args)?,
        "gfxoff" => parse_gfxoff(sub_args)?,
        "serve" => parse_serve(sub_args)?,
        "watch" => parse_watch(sub_args)?,
        other => return Err(format!("unknown subcommand '{other}'\n\n{USAGE}")),
    };

    Ok(CliArgs { slot, command })
}

fn parse_bank_flags(args: &[String]) -> Result<(GrbmSelection, bool), String> {
    let mut use_grbm = false;
    let mut se = GRBM_BROADCAST;
    let mut sh = GRBM_BROADCAST;
    let mut inst = GRBM_BROADCAST;
    let mut i_know = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--se" => {
                let v = args.get(i + 1).ok_or("--se requires a value")?;
                se = parse_axis(v, "--se")?;
                use_grbm = true;
                i += 2;
            }
            "--sh" => {
                let v = args.get(i + 1).ok_or("--sh requires a value")?;
                sh = parse_axis(v, "--sh")?;
                use_grbm = true;
                i += 2;
            }
            "--inst" => {
                let v = args.get(i + 1).ok_or("--inst requires a value")?;
                inst = parse_axis(v, "--inst")?;
                use_grbm = true;
                i += 2;
            }
            "--grbm" => {
                use_grbm = true;
                if let Some(next) = args.get(i + 1)
                    && !next.starts_with('-')
                    && next.contains(':')
                {
                    let (g_se, g_sh, g_inst) = parse_grbm_triplet(next)?;
                    se = g_se;
                    sh = g_sh;
                    inst = g_inst;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            "--i-know" => {
                i_know = true;
                i += 1;
            }
            other => {
                if let Some(v) = other.strip_prefix("--grbm=") {
                    let (g_se, g_sh, g_inst) = parse_grbm_triplet(v)?;
                    se = g_se;
                    sh = g_sh;
                    inst = g_inst;
                    use_grbm = true;
                    i += 1;
                } else {
                    return Err(format!("unexpected argument '{other}'"));
                }
            }
        }
    }

    let sel = if use_grbm {
        GrbmSelection::Bank { se, sh, inst }
    } else {
        GrbmSelection::None
    };
    Ok((sel, i_know))
}

fn parse_read(args: &[String]) -> Result<Command, String> {
    let off_raw = args.first().ok_or("read requires <byteoff>")?;
    let byte_offset = parse_u32(off_raw)?;
    let (grbm, i_know) = parse_bank_flags(&args[1..])?;
    if i_know {
        return Err("--i-know is only valid for the write subcommand".to_string());
    }
    Ok(Command::Read { byte_offset, grbm })
}

fn parse_read_all(args: &[String]) -> Result<Command, String> {
    let off_raw = args
        .first()
        .ok_or("read-all-instances requires <byteoff>")?;
    let byte_offset = parse_u32(off_raw)?;

    let mut se_count: Option<u32> = None;
    let mut sh_count: u32 = 0;
    let mut inst_count: Option<u32> = None;
    let mut pair_u64 = false;

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--se-count" => {
                let v = args.get(i + 1).ok_or("--se-count requires a value")?;
                se_count = Some(parse_u32(v)?);
                i += 2;
            }
            "--sh-count" => {
                let v = args.get(i + 1).ok_or("--sh-count requires a value")?;
                sh_count = parse_u32(v)?;
                i += 2;
            }
            "--inst-count" => {
                let v = args.get(i + 1).ok_or("--inst-count requires a value")?;
                inst_count = Some(parse_u32(v)?);
                i += 2;
            }
            "--u64" => {
                pair_u64 = true;
                i += 1;
            }
            other => return Err(format!("unexpected argument '{other}'")),
        }
    }

    let se_count = se_count.ok_or("read-all-instances requires --se-count N")?;
    let inst_count = inst_count.ok_or("read-all-instances requires --inst-count N")?;
    if inst_count == 0 {
        return Err("--inst-count must be at least 1".to_string());
    }
    if se_count > 16 || sh_count > 8 || inst_count > 128 {
        return Err(format!(
            "count out of bounds (se={se_count} <= 16, sh={sh_count} <= 8, inst={inst_count} <= 128)"
        ));
    }

    Ok(Command::ReadAllInstances {
        byte_offset,
        se_count,
        sh_count,
        inst_count,
        pair_u64,
    })
}

fn parse_write(args: &[String]) -> Result<Command, String> {
    if args.len() < 2 {
        return Err("write requires <byteoff> <value> --i-know".to_string());
    }
    let byte_offset = parse_u32(&args[0])?;
    let value = parse_u32(&args[1])?;
    let (grbm, i_know) = parse_bank_flags(&args[2..])?;
    if !i_know {
        return Err(
            "refusing register write without --i-know (hardware register writes can hang the GPU)"
                .to_string(),
        );
    }
    Ok(Command::Write {
        byte_offset,
        value,
        grbm,
        i_know,
    })
}

fn parse_gfxoff(args: &[String]) -> Result<Command, String> {
    if args.len() != 1 {
        return Err("gfxoff requires exactly one action: hold, release, or status".to_string());
    }
    let action = match args[0].as_str() {
        "hold" => GfxOffAction::Hold,
        "release" => GfxOffAction::Release,
        "status" => GfxOffAction::Status,
        other => {
            return Err(format!(
                "invalid gfxoff action '{other}' (expected hold, release, or status)"
            ));
        }
    };
    Ok(Command::GfxOff { action })
}

fn parse_serve(args: &[String]) -> Result<Command, String> {
    let mut window_ms = DEFAULT_WINDOW_MS;
    let mut ttl_min = DEFAULT_TTL_MIN;
    let mut group: Option<String> = None;

    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        if arg == "--window-ms" {
            let v = args.get(i + 1).ok_or("--window-ms requires a value")?;
            window_ms = parse_u32(v)?;
            i += 2;
        } else if let Some(v) = arg.strip_prefix("--window-ms=") {
            window_ms = parse_u32(v)?;
            i += 1;
        } else if arg == "--ttl-min" {
            let v = args.get(i + 1).ok_or("--ttl-min requires a value")?;
            ttl_min = parse_u32(v)?;
            i += 2;
        } else if let Some(v) = arg.strip_prefix("--ttl-min=") {
            ttl_min = parse_u32(v)?;
            i += 1;
        } else if arg == "--group" {
            let v = args.get(i + 1).ok_or("--group requires a group name")?;
            group = Some(v.clone());
            i += 2;
        } else if let Some(v) = arg.strip_prefix("--group=") {
            group = Some(v.to_string());
            i += 1;
        } else {
            return Err(format!("unexpected argument '{arg}' for serve"));
        }
    }

    if !(MIN_WINDOW_MS..=MAX_WINDOW_MS).contains(&window_ms) {
        return Err(format!(
            "--window-ms must be between {MIN_WINDOW_MS} and {MAX_WINDOW_MS} (got {window_ms})"
        ));
    }
    if !(1..=MAX_TTL_MIN).contains(&ttl_min) {
        return Err(format!(
            "--ttl-min must be between 1 and {MAX_TTL_MIN} (got {ttl_min})"
        ));
    }

    Ok(Command::Serve {
        window_ms,
        ttl_min,
        group,
    })
}

fn parse_watch(args: &[String]) -> Result<Command, String> {
    let mut socket_path = PathBuf::from(DEFAULT_SOCKET_PATH);
    let mut count: Option<u64> = None;
    let mut raw = false;

    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        if arg == "--socket" {
            let v = args.get(i + 1).ok_or("--socket requires a path")?;
            socket_path = PathBuf::from(v);
            i += 2;
        } else if let Some(v) = arg.strip_prefix("--socket=") {
            socket_path = PathBuf::from(v);
            i += 1;
        } else if arg == "--count" {
            let v = args.get(i + 1).ok_or("--count requires a number")?;
            let n = v
                .parse::<u64>()
                .map_err(|_| format!("invalid --count value '{v}'"))?;
            if n == 0 {
                return Err("--count must be at least 1".to_string());
            }
            count = Some(n);
            i += 2;
        } else if let Some(v) = arg.strip_prefix("--count=") {
            let n = v
                .parse::<u64>()
                .map_err(|_| format!("invalid --count value '{v}'"))?;
            if n == 0 {
                return Err("--count must be at least 1".to_string());
            }
            count = Some(n);
            i += 1;
        } else if arg == "--raw" {
            raw = true;
            i += 1;
        } else {
            return Err(format!("unexpected argument '{arg}' for watch"));
        }
    }

    Ok(Command::Watch {
        socket_path,
        count,
        raw,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_read_global_and_banked() {
        let a = parse_args(["--slot", "0000:03:00.0", "read", "0x36020"]).unwrap();
        assert_eq!(a.slot.as_deref(), Some("0000:03:00.0"));
        assert_eq!(
            a.command,
            Command::Read {
                byte_offset: 0x36020,
                grbm: GrbmSelection::None,
            }
        );

        let b = parse_args([
            "read",
            "0x34980",
            "--se",
            "1",
            "--inst",
            "5",
            "--slot=0000:03:00.0",
        ])
        .unwrap();
        assert_eq!(
            b.command,
            Command::Read {
                byte_offset: 0x34980,
                grbm: GrbmSelection::Bank {
                    se: 1,
                    sh: GRBM_BROADCAST,
                    inst: 5,
                },
            }
        );
    }

    #[test]
    fn parses_read_all_instances() {
        let a = parse_args([
            "--slot",
            "0000:03:00.0",
            "read-all-instances",
            "0x34e00",
            "--se-count",
            "0",
            "--inst-count",
            "32",
            "--u64",
        ])
        .unwrap();
        assert_eq!(
            a.command,
            Command::ReadAllInstances {
                byte_offset: 0x34e00,
                se_count: 0,
                sh_count: 0,
                inst_count: 32,
                pair_u64: true,
            }
        );

        assert!(
            parse_args([
                "--slot",
                "0000:03:00.0",
                "read-all-instances",
                "0x34e00",
                "--se-count",
                "4",
                "--inst-count",
                "0",
            ])
            .is_err()
        );
    }

    #[test]
    fn write_requires_i_know_and_supports_grbm_forms() {
        assert!(parse_args(["--slot", "0000:03:00.0", "write", "0x36020", "0x1"]).is_err());

        let w1 = parse_args([
            "--slot",
            "0000:03:00.0",
            "write",
            "0x36800",
            "0x3",
            "--grbm",
            "--i-know",
        ])
        .unwrap();
        assert_eq!(
            w1.command,
            Command::Write {
                byte_offset: 0x36800,
                value: 3,
                grbm: GrbmSelection::Bank {
                    se: GRBM_BROADCAST,
                    sh: GRBM_BROADCAST,
                    inst: GRBM_BROADCAST,
                },
                i_know: true,
            }
        );

        let w2 = parse_args([
            "--slot",
            "0000:03:00.0",
            "write",
            "0x36880",
            "1",
            "--grbm",
            "2:all:3",
            "--i-know",
        ])
        .unwrap();
        assert_eq!(
            w2.command,
            Command::Write {
                byte_offset: 0x36880,
                value: 1,
                grbm: GrbmSelection::Bank {
                    se: 2,
                    sh: GRBM_BROADCAST,
                    inst: 3,
                },
                i_know: true,
            }
        );
    }

    #[test]
    fn parses_gfxoff_and_rejects_bad_slot() {
        let hold = parse_args(["--slot", "0000:03:00.0", "gfxoff", "hold"]).unwrap();
        assert_eq!(
            hold.command,
            Command::GfxOff {
                action: GfxOffAction::Hold
            }
        );

        let rel = parse_args(["--slot", "0000:03:00.0", "gfxoff", "release"]).unwrap();
        assert_eq!(
            rel.command,
            Command::GfxOff {
                action: GfxOffAction::Release
            }
        );

        assert!(parse_args(["--slot", "../03:00.0", "gfxoff", "hold"]).is_err());
        assert!(parse_args(["read", "0x36020"]).is_err());
    }

    #[test]
    fn parses_serve_and_watch_subcommands() {
        let s_def = parse_args(["serve", "--slot", "0000:03:00.0"]).unwrap();
        assert_eq!(s_def.slot.as_deref(), Some("0000:03:00.0"));
        assert_eq!(
            s_def.command,
            Command::Serve {
                window_ms: 100,
                ttl_min: 15,
                group: None,
            }
        );

        let s_custom = parse_args([
            "serve",
            "--slot=0000:03:00.0",
            "--window-ms",
            "200",
            "--ttl-min=5",
            "--group",
            "video",
        ])
        .unwrap();
        assert_eq!(
            s_custom.command,
            Command::Serve {
                window_ms: 200,
                ttl_min: 5,
                group: Some("video".to_string()),
            }
        );

        assert!(parse_args(["serve", "--slot", "0000:03:00.0", "--window-ms", "5"]).is_err());
        assert!(parse_args(["serve", "--slot", "0000:03:00.0", "--ttl-min", "0"]).is_err());
        assert!(parse_args(["serve", "--slot", "0000:03:00.0", "--ttl-min", "16"]).is_err());
        assert!(parse_args(["serve"]).is_err());

        let w_def = parse_args(["watch"]).unwrap();
        assert_eq!(w_def.slot, None);
        assert_eq!(
            w_def.command,
            Command::Watch {
                socket_path: PathBuf::from(DEFAULT_SOCKET_PATH),
                count: None,
                raw: false,
            }
        );

        let w_custom = parse_args([
            "watch",
            "--socket",
            "/tmp/custom.sock",
            "--count=10",
            "--raw",
        ])
        .unwrap();
        assert_eq!(
            w_custom.command,
            Command::Watch {
                socket_path: PathBuf::from("/tmp/custom.sock"),
                count: Some(10),
                raw: true,
            }
        );
    }
}
