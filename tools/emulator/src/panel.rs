use crate::panel_common::{
    cmd_history_entry, expect_len, ram_history_entry, FlushOutcome, HISTORY_DEEP_SLEEP,
    HISTORY_RESET,
};
use display::epd::{
    ram_x_counter, ram_x_range, ram_y_counter, ram_y_range, red_ram_source, RedRamSource,
    RefreshMode, SpiOp, CMD_DEEP_SLEEP, CMD_DISPLAY_UPDATE_CTRL1, CMD_DISPLAY_UPDATE_CTRL2,
    CMD_MASTER_ACTIVATION, CMD_SET_RAM_X_COUNTER, CMD_SET_RAM_X_RANGE, CMD_SET_RAM_Y_COUNTER,
    CMD_SET_RAM_Y_RANGE, CMD_WRITE_RAM_BW, CMD_WRITE_RAM_RED, INIT_SEQUENCE,
};
use display::fb::Framebuffer;
use display::{FB_BYTES, HEIGHT, ROW_BYTES, WIDTH};

/// Stands in for the random contents of a RAM nothing has written yet.
static UNWRITTEN_RAM: [u8; FB_BYTES] = [0xA5; FB_BYTES];

#[derive(Debug)]
pub struct PanelModel {
    bw_ram: [u8; FB_BYTES],
    red_ram: [u8; FB_BYTES],
    /// Whether each RAM was written since the last reset. The init sequence
    /// fills neither, so until then they hold whatever power-up left.
    bw_written: bool,
    red_written: bool,
    deep_sleep: bool,
    initialized: bool,
    x_range: [u8; 4],
    y_range: [u8; 4],
    x_counter: [u8; 2],
    y_counter: [u8; 2],
    update_ctrl1: [u8; 2],
    update_ctrl2: u8,
    last_refresh: Option<RefreshMode>,
    history: Vec<String>,
}

impl PanelModel {
    pub fn new() -> Self {
        Self {
            bw_ram: UNWRITTEN_RAM,
            red_ram: UNWRITTEN_RAM,
            bw_written: false,
            red_written: false,
            deep_sleep: false,
            initialized: false,
            x_range: [0; 4],
            y_range: [0; 4],
            x_counter: [0; 2],
            y_counter: [0; 2],
            update_ctrl1: [0; 2],
            update_ctrl2: 0,
            last_refresh: None,
            history: Vec::new(),
        }
    }

    pub fn init_sequence(&mut self) -> Result<(), String> {
        for op in INIT_SEQUENCE {
            match *op {
                SpiOp::Reset => self.reset(),
                SpiOp::WaitBusy => self.wait_busy(),
                SpiOp::Command { cmd, data } => self.command(cmd, data)?,
            }
        }
        self.initialized = true;
        Ok(())
    }

    pub fn command(&mut self, cmd: u8, data: &[u8]) -> Result<(), String> {
        if self.deep_sleep && cmd != display::epd::CMD_SW_RESET {
            return Err(format!("command 0x{cmd:02X} while panel is asleep"));
        }
        match cmd {
            CMD_SET_RAM_X_RANGE => self.copy_exact_4(cmd, data, true)?,
            CMD_SET_RAM_Y_RANGE => self.copy_exact_4(cmd, data, false)?,
            CMD_SET_RAM_X_COUNTER => {
                expect_len(cmd, data, 2)?;
                self.x_counter.copy_from_slice(data);
            }
            CMD_SET_RAM_Y_COUNTER => {
                expect_len(cmd, data, 2)?;
                self.y_counter.copy_from_slice(data);
            }
            CMD_DISPLAY_UPDATE_CTRL1 => {
                expect_len(cmd, data, 2)?;
                self.update_ctrl1.copy_from_slice(data);
            }
            CMD_DISPLAY_UPDATE_CTRL2 => {
                expect_len(cmd, data, 1)?;
                self.update_ctrl2 = data[0];
            }
            CMD_MASTER_ACTIVATION => expect_len(cmd, data, 0)?,
            CMD_DEEP_SLEEP => {
                expect_len(cmd, data, 1)?;
                self.deep_sleep = true;
            }
            _ => {}
        }
        self.history.push(cmd_history_entry(cmd, data));
        Ok(())
    }

    pub fn write_framebuffer_bw(&mut self, fb: &Framebuffer) -> Result<(), String> {
        self.write_framebuffer(CMD_WRITE_RAM_BW, fb)
    }

    #[allow(dead_code)]
    pub fn write_framebuffer_red(&mut self, fb: &Framebuffer) -> Result<(), String> {
        self.write_framebuffer(CMD_WRITE_RAM_RED, fb)
    }

    pub fn flush(
        &mut self,
        current: &Framebuffer,
        previous: &Framebuffer,
        mode: RefreshMode,
        previous_staged: bool,
    ) -> Result<FlushOutcome, String> {
        self.write_framebuffer_bw(current)?;
        match red_ram_source(mode, previous_staged) {
            None => {}
            Some(RedRamSource::Previous) => self.write_framebuffer_red(previous)?,
            Some(RedRamSource::Current) => self.write_framebuffer_red(current)?,
        }
        self.refresh(mode)?;
        // Every sequence here ends on a completed BUSY wait, so nothing is
        // owed. The UC8253's clean plans are why `FlushOutcome` carries this.
        Ok(FlushOutcome {
            effective_mode: mode,
            settle_ms: 0,
            // Match the SSD1677 firmware backend, which conservatively
            // always prestages RED after a render.
            old_plane_synced: false,
        })
    }

    /// Counterpart to the UC8253 model's `settle`, so one caller drives both
    /// panels. Nothing is ever owed here, so the only check is that the caller
    /// is not holding an interval it invented.
    pub fn settle(&mut self, ms: u16) -> Result<(), String> {
        if ms == 0 {
            Ok(())
        } else {
            Err(format!("settled {ms}ms against an owed 0ms"))
        }
    }

    pub fn prestage_previous(&mut self, fb: &Framebuffer) -> Result<(), String> {
        self.write_framebuffer_red(fb)
    }

    pub fn refresh(&mut self, mode: RefreshMode) -> Result<(), String> {
        // Strict for every mode, RED bypass or not: init leaves both RAMs
        // unwritten, so the first flush has to write both.
        if !self.bw_written || !self.red_written {
            return Err(format!(
                "refresh {mode:?} with unwritten RAM (bw written {}, red written {})",
                self.bw_written, self.red_written
            ));
        }
        if mode == RefreshMode::FastClean {
            self.command(
                display::epd::CMD_WRITE_TEMPERATURE,
                &display::epd::FAST_CLEAN_TEMPERATURE,
            )?;
        }
        self.command(
            CMD_DISPLAY_UPDATE_CTRL1,
            &display::epd::update_control_1(mode),
        )?;
        self.command(
            CMD_DISPLAY_UPDATE_CTRL2,
            &[display::epd::update_control_2(mode, true, false)],
        )?;
        self.command(CMD_MASTER_ACTIVATION, &[])?;
        if mode == RefreshMode::FastClean {
            // Mirror the firmware's post-clean sensor temperature re-load.
            self.command(
                CMD_DISPLAY_UPDATE_CTRL2,
                &[display::epd::UPDATE_SEQUENCE_LOAD_TEMP],
            )?;
            self.command(CMD_MASTER_ACTIVATION, &[])?;
        }
        self.last_refresh = Some(mode);
        self.history.push(format!("refresh {mode:?}"));
        Ok(())
    }

    pub fn deep_sleep(&mut self) -> Result<(), String> {
        self.command(
            CMD_DISPLAY_UPDATE_CTRL2,
            &[display::epd::update_control_2(
                RefreshMode::PowerDown,
                true,
                false,
            )],
        )?;
        self.command(CMD_MASTER_ACTIVATION, &[])?;
        self.command(CMD_DEEP_SLEEP, &[0x01])?;
        self.history.push(HISTORY_DEEP_SLEEP.into());
        Ok(())
    }

    pub fn last_refresh(&self) -> Option<RefreshMode> {
        self.last_refresh
    }

    pub fn is_deep_sleep(&self) -> bool {
        self.deep_sleep
    }

    pub fn history(&self) -> &[String] {
        &self.history
    }

    fn write_framebuffer(&mut self, ram_command: u8, fb: &Framebuffer) -> Result<(), String> {
        if self.deep_sleep {
            return Err("RAM write while panel is asleep".into());
        }
        if !self.initialized {
            return Err("RAM write before init sequence".into());
        }
        self.command(CMD_SET_RAM_X_RANGE, &ram_x_range(display::Rect::FULL))?;
        self.command(CMD_SET_RAM_Y_RANGE, &ram_y_range(display::Rect::FULL))?;
        self.command(CMD_SET_RAM_X_COUNTER, &ram_x_counter(display::Rect::FULL))?;
        self.command(CMD_SET_RAM_Y_COUNTER, &ram_y_counter(display::Rect::FULL))?;
        let target = match ram_command {
            CMD_WRITE_RAM_BW => {
                self.bw_written = true;
                &mut self.bw_ram
            }
            CMD_WRITE_RAM_RED => {
                self.red_written = true;
                &mut self.red_ram
            }
            _ => return Err(format!("unsupported RAM command 0x{ram_command:02X}")),
        };
        let mut y = 0;
        while y < HEIGHT {
            let band = fb.band(y, display::BAND_ROWS);
            let start = y * ROW_BYTES;
            target[start..start + band.len()].copy_from_slice(band);
            y += display::BAND_ROWS;
        }
        self.history
            .push(ram_history_entry(ram_command, WIDTH, HEIGHT));
        Ok(())
    }

    fn reset(&mut self) {
        self.deep_sleep = false;
        self.initialized = false;
        // Deep sleep mode 1 keeps the RAMs, a power cut does not. Model the
        // power cut, the case no flush may depend on.
        self.bw_ram = UNWRITTEN_RAM;
        self.red_ram = UNWRITTEN_RAM;
        self.bw_written = false;
        self.red_written = false;
        self.history.push(HISTORY_RESET.into());
    }

    fn wait_busy(&mut self) {
        self.history.push("wait_busy".into());
    }

    fn copy_exact_4(&mut self, cmd: u8, data: &[u8], x: bool) -> Result<(), String> {
        expect_len(cmd, data, 4)?;
        if x {
            self.x_range.copy_from_slice(data);
        } else {
            self.y_range.copy_from_slice(data);
        }
        Ok(())
    }
}

impl Default for PanelModel {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn init_sequence_is_accepted() {
        let mut panel = PanelModel::new();
        panel.init_sequence().unwrap();
        assert!(panel.initialized);
    }

    #[test]
    fn full_framebuffer_bw_write_is_accepted() {
        let mut panel = PanelModel::new();
        panel.init_sequence().unwrap();
        panel.write_framebuffer_bw(&Framebuffer::new()).unwrap();
    }

    #[test]
    fn invalid_command_lengths_are_rejected() {
        let mut panel = PanelModel::new();
        let err = panel.command(CMD_SET_RAM_X_RANGE, &[0, 1]).unwrap_err();
        assert!(err.contains("expected 4"));
    }

    #[test]
    fn refresh_records_mode() {
        let mut panel = PanelModel::new();
        panel.init_sequence().unwrap();
        panel.write_framebuffer_bw(&Framebuffer::new()).unwrap();
        panel.write_framebuffer_red(&Framebuffer::new()).unwrap();
        panel.refresh(RefreshMode::Fast).unwrap();
        assert_eq!(panel.last_refresh(), Some(RefreshMode::Fast));
    }

    #[test]
    fn first_flush_after_any_init_writes_both_rams() {
        let mut previous = Framebuffer::new();
        previous.clear(true);
        let mut current = Framebuffer::new();
        current.clear(false);
        for mode in [
            RefreshMode::Full,
            RefreshMode::Fast,
            RefreshMode::FastClean,
            RefreshMode::PowerDown,
        ] {
            let mut panel = PanelModel::new();
            // A cold boot, then a wake after a display sleep.
            for _ in 0..2 {
                panel.init_sequence().unwrap();
                assert_eq!(panel.bw_ram, UNWRITTEN_RAM);
                assert_eq!(panel.red_ram, UNWRITTEN_RAM);
                let owed = panel.flush(&current, &previous, mode, false).unwrap();
                panel.settle(owed.settle_ms).unwrap();
                assert_eq!(&panel.bw_ram[..], current.bytes(), "{mode:?}");
                let red = if mode == RefreshMode::Fast {
                    &previous
                } else {
                    &current
                };
                assert_eq!(&panel.red_ram[..], red.bytes(), "{mode:?}");
                panel.deep_sleep().unwrap();
            }
        }
    }

    #[test]
    fn a_stale_prestage_claim_after_init_is_refused() {
        let mut panel = PanelModel::new();
        let fb = Framebuffer::new();
        panel.init_sequence().unwrap();
        assert!(panel.flush(&fb, &fb, RefreshMode::Fast, true).is_err());
    }

    #[test]
    fn deep_sleep_blocks_ram_writes() {
        let mut panel = PanelModel::new();
        panel.init_sequence().unwrap();
        panel.deep_sleep().unwrap();
        assert!(panel.write_framebuffer_bw(&Framebuffer::new()).is_err());
    }
}
