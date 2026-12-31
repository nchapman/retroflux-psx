//! Lab controls belong to the receiving interpreter, not the state it imports.
use super::System;
use retroflux_sdk::{CoreError, CoreOption};

pub(crate) const ISSUE: CoreOption = CoreOption::new(
    "retroflux_psx_issue_cost",
    "Lab: interpreter issue tick cost (%)",
    "100",
    &["100", "95", "105", "99", "101"],
)
.startup_only();
pub(crate) const DRAW: CoreOption = CoreOption::new(
    "retroflux_psx_draw_cost",
    "Lab: interpreter GP0 command cost (%)",
    "100",
    &["100", "70", "130", "95", "105"],
)
.startup_only();

impl System {
    pub(crate) fn configure_timing(&mut self, options: &[(&str, &str)]) -> Result<(), CoreError> {
        let issue = Cost::read(ISSUE, options)?;
        let draw = Cost::read(DRAW, options)?;
        if (issue.changed() || draw.changed())
            && (self.recompiler.is_some()
                || !options.contains(&(crate::CPU, "interpreter"))
                || options.contains(&(crate::CPU, "recompiler")))
        {
            return Err("Lab timing controls require retroflux_psx_cpu=interpreter".into());
        }
        self.cpu.issue_cost = issue;
        self.bus.devices.gpu.draw_cost = draw;
        Ok(())
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Cost {
    percent: u32,
    remainder: u32,
}

impl Default for Cost {
    fn default() -> Self {
        Self {
            percent: 100,
            remainder: 0,
        }
    }
}

impl Cost {
    fn read(option: CoreOption, options: &[(&str, &str)]) -> Result<Self, CoreError> {
        let Some(&(_, value)) = options.iter().find(|(key, _)| *key == option.key) else {
            return Ok(Self::default());
        };
        if !option.values.contains(&value) {
            return Err(format!("unsupported {}={value}", option.key).into());
        }
        Ok(Self {
            percent: value.parse().expect("numeric timing option"),
            remainder: 0,
        })
    }

    pub(crate) fn changed(self) -> bool {
        self.percent != 100
    }

    pub(crate) fn restarted(self) -> Self {
        Self {
            remainder: 0,
            ..self
        }
    }

    // Carry hundredths even for single ticks. A GP0 charge is at most
    // MAX_COST, so scaling by at most 130 fits comfortably in u32.
    pub(crate) fn charge(&mut self, ticks: u32) -> u32 {
        let total = self.remainder + ticks * self.percent;
        self.remainder = total % 100;
        total / 100
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CPU, Core, system::adapter_tests::mounted};
    use retroflux_sdk::Emulator;

    #[test]
    fn only_the_interpreter_accepts_nudges() {
        let mut core = mounted();
        for option in [ISSUE, DRAW] {
            assert!(
                Core::OPTIONS
                    .iter()
                    .any(|o| o.key == option.key && o.startup_only)
            );
            let configure = |value| [(CPU, "recompiler"), (option.key, value)];
            core.system.configure_timing(&configure("100")).unwrap();
            assert!(
                core.system
                    .configure_timing(&configure(option.values[1]))
                    .is_err()
            );
            assert!(
                core.system
                    .configure_timing(&[(CPU, "interpreter"), (option.key, "0")])
                    .is_err()
            );
        }
    }

    #[test]
    fn nudges_keep_the_recompiler_and_loose_drawing_off() {
        for option in [ISSUE, DRAW] {
            let mut machine = mounted().system;
            let options = [(CPU, "interpreter"), (option.key, option.values[1])];
            assert!(
                machine
                    .configure_timing(&[options[0], options[1], (CPU, "recompiler")])
                    .is_err()
            );
            if machine.recompile(true) {
                assert!(machine.configure_timing(&options).is_err());
                machine.recompile(false);
            }
            machine.configure_timing(&options).unwrap();
            assert!(!machine.recompile(true));
            assert!(!machine.gpu().loose());
        }
    }

    #[test]
    fn fractional_issue_disables_cached_scanline_poll_folding() {
        let poll = [0x9509_1110, 0, 0x1000_fffd, 0];
        for value in ISSUE.values {
            crate::system::tests::check_configured_poll(&poll, 0x100, *value == "100", |machine| {
                machine
                    .configure_timing(&[(CPU, "interpreter"), (ISSUE.key, value)])
                    .unwrap();
            });
        }
    }

    #[test]
    fn reset_retains_prices_but_restarts_fractional_charges() {
        let mut machine = mounted().system;
        machine
            .configure_timing(&[(CPU, "interpreter"), (ISSUE.key, "95"), (DRAW.key, "70")])
            .unwrap();
        for _ in 0..2 {
            // A copy costs 2 setup ticks plus two per pixel. 38 * 70% = 26.6.
            for word in [0x8000_0000, 0, 32, 0x0001_0012] {
                machine.bus.devices.gpu.write(0x1f80_1810, word);
            }
            assert_eq!(machine.gpu().busy_clocks(), 13);
            machine.step().unwrap();
            assert_eq!(machine.cpu().cycles(), 4); // fetch + floor(0.95)
            machine.reset();
        }
    }

    #[test]
    fn draw_fraction_carries_across_vram_copies() {
        for (price, busy) in [("70", 65), ("130", 230)] {
            let mut machine = mounted().system;
            machine
                .configure_timing(&[(CPU, "interpreter"), (DRAW.key, price)])
                .unwrap();
            let gpu = &mut machine.bus.devices.gpu;
            gpu.advance(128); // Bank 256 draw ticks before issuing the copies.
            for width in [18, 18, 18, 18, 18, 179] {
                for word in [0x8000_0000, 0, 256, 1 << 16 | width] {
                    gpu.write(0x1f80_1810, word);
                }
            }
            // Scale 5 * 38 + 360 ticks together before subtracting the bank.
            assert_eq!(gpu.busy_clocks(), busy, "{price}");
        }
    }

    #[test]
    fn issue_cost_changes_work_completed_in_a_frame_after_import() {
        // An uncached branch back to itself with ADDIU r1,r1,1 in its slot.
        let new = || {
            System::from_memory(crate::bus::Memory::with_program(&[
                0x1000_ffff,
                0x2421_0001,
            ]))
        };
        let mut state = vec![0; System::STATE_BYTES];
        new().serialize(&mut state).unwrap();
        let [cheap, stock, dear] = ["95", "100", "105"].map(|value| {
            let mut machine = new();
            machine
                .configure_timing(&[(CPU, "interpreter"), (ISSUE.key, value)])
                .unwrap();
            machine.unserialize(&state).unwrap();
            machine.run_frame(0).unwrap();
            machine.cpu().reg(1)
        });
        assert!(cheap > stock && stock > dear, "{cheap}, {stock}, {dear}");
    }

    #[test]
    fn each_control_starts_from_the_same_exact_state() {
        const GP0: u32 = 0x1f80_1810;
        let mut source = mounted();
        // Save partway through a fill so that the imported packet must issue
        // at the receiver's price. No clocks have passed on either device.
        let gpu = &mut source.system.bus.devices.gpu;
        gpu.write(GP0, 0x0200_00ff);
        gpu.write(GP0, 0);
        let mut exact = vec![0; Core::STATE_BYTES];
        source.serialize(&mut exact).unwrap();
        for (key, value, cpu_cycles, busy) in [
            (ISSUE.key, "100", 105, 152),
            (ISSUE.key, "95", 103, 152),
            (ISSUE.key, "105", 106, 152),
            (DRAW.key, "70", 105, 106),
            (DRAW.key, "130", 105, 197),
        ] {
            let mut target = mounted();
            target
                .system
                .configure_timing(&[(CPU, "interpreter"), (key, value)])
                .unwrap();
            // Repeat with fractional charges left over in the discarded future.
            for _ in 0..2 {
                target.unserialize(&exact).unwrap();
                let mut restored = vec![0; Core::STATE_BYTES];
                target.serialize(&mut restored).unwrap();
                assert!(exact == restored);
                let gpu = &mut target.system.bus.devices.gpu;
                gpu.write(GP0, 15 << 16 | 64);
                // 2 + 46 + 15 * (9 + 64/8) draw ticks; two per CPU clock.
                assert_eq!(gpu.busy_clocks(), busy, "{key}={value}");
                gpu.write(GP0, 0x1f00_0000); // IRQ behind the fill
                // Each uncached instruction pays four fetch clocks and one
                // issue tick. Only the latter is subject to the CPU control.
                for _ in 0..21 {
                    target.system.step().unwrap();
                }
                assert_eq!(target.system.cpu().cycles(), cpu_cycles, "{key}={value}");
                while target.system.cpu().cycles() < 128 {
                    target.system.step().unwrap();
                }
                assert_eq!(target.system.gpu().irq_pending(), busy <= 128);
            }
        }
    }
}
