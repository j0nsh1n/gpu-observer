use std::process::ExitCode;

use counters::allowlist::{lookup_read, lookup_write};
use counters::cli::{Command, GfxOffAction, fmt_axis, parse_args};
use counters::debugfs::{Regs2Device, read_gfxoff_state, set_gfxoff_enabled};
use counters::ioctl::{GRBM_BROADCAST, Regs2IocDataV2};
use counters::serve::run_serve_production;
use counters::watch::run_watch;

fn run() -> Result<u8, String> {
    let args = parse_args(std::env::args().skip(1))?;

    match args.command {
        Command::Read { byte_offset, grbm } => {
            let slot = args.slot.as_deref().ok_or("missing --slot")?;
            let spec = lookup_read(byte_offset)?;
            let dev = Regs2Device::open_for_slot(slot, false)?;
            let state = grbm.to_iocdata();
            let val = dev.read_u32(byte_offset, &state)?;
            println!(
                "READ {} 0x{:05x} ({}) = 0x{:08x} ({})",
                spec.name,
                spec.byte_offset,
                grbm.display_bank(),
                val,
                val
            );
        }
        Command::ReadAllInstances {
            byte_offset,
            se_count,
            sh_count,
            inst_count,
            pair_u64,
        } => {
            let slot = args.slot.as_deref().ok_or("missing --slot")?;
            let spec = lookup_read(byte_offset)?;
            let hi_offset = if pair_u64 {
                Some(spec.paired_hi.ok_or_else(|| {
                    format!(
                        "--u64 requires a *_LO counter register; {} (0x{:x}) has no paired HI register",
                        spec.name, spec.byte_offset
                    )
                })?)
            } else {
                None
            };

            let dev = Regs2Device::open_for_slot(slot, false)?;

            let se_values: Vec<u32> = if se_count == 0 {
                vec![GRBM_BROADCAST]
            } else {
                (0..se_count).collect()
            };
            let sh_values: Vec<u32> = if sh_count == 0 {
                vec![GRBM_BROADCAST]
            } else {
                (0..sh_count).collect()
            };

            let mut sum: u128 = 0;
            let mut nonzero: u32 = 0;
            let mut total: u32 = 0;

            for &se in &se_values {
                for &sh in &sh_values {
                    for inst in 0..inst_count {
                        let state = Regs2IocDataV2::with_grbm(se, sh, inst);
                        total += 1;
                        if let Some(hi_off) = hi_offset {
                            let lo = dev.read_u32(byte_offset, &state)?;
                            let hi = dev.read_u32(hi_off, &state)?;
                            let v = u64::from(lo) | (u64::from(hi) << 32);
                            sum += u128::from(v);
                            if v != 0 {
                                nonzero += 1;
                            }
                            println!(
                                "{} 0x{:05x} se={} sh={} inst={} lo=0x{:08x} hi=0x{:08x} u64={} (0x{:016x})",
                                spec.name,
                                spec.byte_offset,
                                fmt_axis(se),
                                fmt_axis(sh),
                                inst,
                                lo,
                                hi,
                                v,
                                v
                            );
                        } else {
                            let v = dev.read_u32(byte_offset, &state)?;
                            sum += u128::from(v);
                            if v != 0 {
                                nonzero += 1;
                            }
                            println!(
                                "{} 0x{:05x} se={} sh={} inst={} val=0x{:08x} ({})",
                                spec.name,
                                spec.byte_offset,
                                fmt_axis(se),
                                fmt_axis(sh),
                                inst,
                                v,
                                v
                            );
                        }
                    }
                }
            }

            println!(
                "SUMMARY {} 0x{:05x} instances={} nonzero={} sum={} (0x{:x})",
                spec.name, spec.byte_offset, total, nonzero, sum, sum
            );
        }
        Command::Write {
            byte_offset,
            value,
            grbm,
            i_know,
        } => {
            if !i_know {
                return Err("refusing register write without --i-know".to_string());
            }
            let slot = args.slot.as_deref().ok_or("missing --slot")?;
            let spec = lookup_write(byte_offset)?;
            let dev = Regs2Device::open_for_slot(slot, true)?;
            let state = grbm.to_iocdata();
            let (old, readback) = dev.write_u32(byte_offset, value, &state)?;
            println!(
                "WRITE {} 0x{:05x} ({}) old=0x{:08x} wrote=0x{:08x} readback=0x{:08x}",
                spec.name,
                spec.byte_offset,
                grbm.display_bank(),
                old,
                value,
                readback
            );
        }
        Command::GfxOff { action } => {
            let slot = args.slot.as_deref().ok_or("missing --slot")?;
            match action {
                GfxOffAction::Status => {
                    let (path, state) = read_gfxoff_state(slot)?;
                    println!("GFXOFF {} state={state}", path.display());
                }
                GfxOffAction::Hold => {
                    let (path, before, after) = set_gfxoff_enabled(slot, false)?;
                    println!(
                        "GFXOFF {} action=hold before={before} after={after}",
                        path.display()
                    );
                }
                GfxOffAction::Release => {
                    let (path, before, after) = set_gfxoff_enabled(slot, true)?;
                    println!(
                        "GFXOFF {} action=release before={before} after={after}",
                        path.display()
                    );
                }
            }
        }
        Command::Serve {
            window_ms,
            ttl_min,
            group,
        } => {
            let slot = args.slot.ok_or("missing --slot")?;
            return run_serve_production(slot, window_ms, ttl_min, group);
        }
        Command::Watch {
            socket_path,
            count,
            raw,
        } => {
            run_watch(&socket_path, count, raw)?;
        }
    }

    Ok(0)
}

fn main() -> ExitCode {
    match run() {
        Ok(code) => ExitCode::from(code),
        Err(msg) => {
            eprintln!("error: {msg}");
            ExitCode::FAILURE
        }
    }
}
