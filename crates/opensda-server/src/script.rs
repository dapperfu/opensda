//! P&E reset scripts (`s32e200_*.mac`) and the console output around a reset.
//!
//! Only the commands the shipped scripts use are understood: `REM` (echoed),
//! `R<n> <v>`, `spr <n> <v>`, `meminit.l <start> <end>` and
//! `execute_opcode <op>`. Numbers follow P&E syntax: `$` or `0x` for hex, a
//! `t` suffix for decimal, otherwise hex.

use crate::devices::{self, Device};
use crate::gdb::target::{TResult, Target, TargetError};

/// Parse a P&E number.
pub fn number(s: &str) -> Option<u32> {
    let s = s.trim();
    if let Some(h) = s.strip_prefix('$').or_else(|| s.strip_prefix("0x")).or_else(|| s.strip_prefix("0X")) {
        return u32::from_str_radix(h, 16).ok();
    }
    if let Some(d) = s.strip_suffix(['t', 'T']) {
        return d.parse().ok();
    }
    u32::from_str_radix(s, 16).ok()
}

/// One executable script line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    Rem(String),
    Gpr(u32, u32),
    Spr(u32, u32),
    MemInit(u32, u32),
    Opcode(u32),
}

/// Parse a script into steps; unknown or malformed lines are skipped.
pub fn parse(text: &str) -> Vec<Step> {
    let mut v = Vec::new();
    for line in text.lines() {
        let line = line.trim_end_matches(['\r', '\n']);
        let t = line.trim();
        if t.is_empty() {
            continue;
        }
        if t.len() >= 3 && t[..3].eq_ignore_ascii_case("REM") {
            v.push(Step::Rem(line.trim_end().to_string()));
            continue;
        }
        let code = t.split(';').next().unwrap_or("").trim();
        let w: Vec<&str> = code.split_whitespace().collect();
        let Some(cmd) = w.first().map(|c| c.to_ascii_lowercase()) else { continue };
        let arg = |i: usize| w.get(i).and_then(|a| number(a));
        let step = match cmd.as_str() {
            "spr" => arg(1).zip(arg(2)).map(|(n, x)| Step::Spr(n, x)),
            "meminit.l" => arg(1).zip(arg(2)).map(|(a, b)| Step::MemInit(a, b)),
            "execute_opcode" => arg(1).map(Step::Opcode),
            c if c.starts_with('r') => c[1..].parse::<u32>().ok().filter(|n| *n < 32).zip(arg(1)).map(|(n, x)| Step::Gpr(n, x)),
            _ => None,
        };
        v.extend(step);
    }
    v
}

/// Run one step against the target, printing what P&E prints.
fn exec(t: &mut dyn Target, s: &Step) -> TResult<()> {
    match s {
        Step::Rem(l) => {
            println!("{l:<200} ");
            Ok(())
        }
        Step::Gpr(n, x) => t.write_reg(*n, *x),
        // GDB register numbers for SPRs are the SPR number plus 100.
        Step::Spr(n, x) => t.write_reg(100 + n, *x),
        Step::MemInit(a, b) => {
            println!("Initializing RAM from ${a:08X} to ${b:08X}. ");
            t.mem_init(*a, *b)
        }
        Step::Opcode(op) => t.execute_opcode(*op),
    }
}

/// Reset the device, run its reset script and report it, exactly as P&E's
/// console shows it. `dir` is the directory printed in front of the script
/// name (P&E prints `<install>/gdi/P&E`).
pub fn reset_with_script(t: &mut dyn Target, dev: &Device, dir: &str) -> TResult<()> {
    println!(" ");
    t.reset(true)?;
    if let Some(text) = devices::script_text(dev.script) {
        let path = format!("{dir}/{}", dev.script);
        println!("Starting reset script ({path}) ...  ");
        for s in parse(text) {
            match exec(t, &s) {
                Ok(()) | Err(TargetError::Unsupported) => {}
                Err(e) => println!("PE-ERROR: {e}"),
            }
        }
        println!(" ");
        println!("Reset script ({path}) completed. ");
        println!(" ");
    }
    println!("{} Device detected. ", dev.name);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers() {
        assert_eq!(number("$7C0007A4"), Some(0x7C00_07A4));
        assert_eq!(number("0x4005FFFF"), Some(0x4005_FFFF));
        assert_eq!(number("624t"), Some(624));
        assert_eq!(number("10"), Some(0x10));
        assert_eq!(number("zz"), None);
    }

    #[test]
    fn mpc574xp_script() {
        let s = parse(devices::script_text("s32e200_mpc574xp.mac").unwrap());
        assert_eq!(s[0], Step::Rem("REM This script is compatible with MPC574xP devices.".into()));
        assert_eq!(s.iter().filter(|x| matches!(x, Step::Gpr(_, 0))).count(), 32);
        assert_eq!(s.last(), Some(&Step::MemInit(0x4000_0000, 0x4005_FFFF)));
        let g = parse("spr 624t $10000000 ; MAS0\nexecute_opcode $7C0007A4 ; tlbwe\nmeminit.l $40000000 $4007FFFF  \n");
        assert_eq!(g, vec![Step::Spr(624, 0x1000_0000), Step::Opcode(0x7C00_07A4), Step::MemInit(0x4000_0000, 0x4007_FFFF)]);
    }
}
