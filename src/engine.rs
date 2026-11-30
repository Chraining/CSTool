//! Death-switch state machine, ported from CS2Toolkit's visual_handler.py ("Boss Key").
//! It contains no Windows calls, so it can be unit-tested.
//! 死亡切屏状态机，移植自 CS2Toolkit 的 visual_handler.py（“Boss Key”）。
//! 这里不包含任何 Windows 调用，因此可以做单元测试。

use std::time::{Duration, Instant};

use crate::config::{Action, Config, TargetType, WindowSel};

/// The fields of one GSI message that the switch logic needs.
/// 切屏逻辑需要的一条 GSI 消息中的字段。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Snapshot {
    pub has_player: bool,
    pub health: i64,
    pub observing: bool,
    pub round_phase: String,
    pub map_phase: String,
}

/// Everything the state machine asks the operating system to do.
/// 状态机要求操作系统执行的所有操作。
pub trait Platform {
    fn schedule_switch_out(&mut self, ms: u32);
    fn start_return_timer(&mut self, ms: u32);
    fn stop_return_timer(&mut self);
    fn schedule_restore_game(&mut self);
    fn restore_game_now(&mut self);
    fn minimize_game(&mut self);
    fn prepare_input_switch(&mut self) -> bool;
    fn input_held(&self) -> bool;
    fn poll_release(&mut self);
    fn resolve_window(&mut self, sel: &WindowSel, rebind: bool) -> Result<Option<WindowSel>, ()>;
    fn activate_window(&mut self, window: &WindowSel) -> bool;
    fn close_window(&mut self, window: &WindowSel);
    fn send_media_key(&mut self);
    /// Asks the target program itself to play or pause. Returns false if it offers no media
    /// control, in which case the play/pause key is used instead.
    /// 直接要求目标程序播放或暂停。如果它不提供媒体控制则返回 false，此时改用播放/暂停键。
    fn media_command(&mut self, play: bool, exe: Option<&str>) -> bool;
    fn schedule_media_check(&mut self, ms: u32);
    fn game_in_front(&self) -> bool;
    fn is_audio_playing(&mut self, app_exe: Option<&str>) -> bool;
    fn open_url(&mut self, url: &str) -> bool;
    fn browser_exe(&self, url: &str) -> Option<String>;
    fn launch_app(&mut self, path: &str) -> bool;
    fn app_exe_name(&mut self, path: &str) -> String;
    fn activate_browser(&mut self, exe: &str) -> bool;
    fn minimize_browser(&mut self, app_exe: Option<&str>);
    fn kill_browsers(&mut self);
    fn kill_app(&mut self, exe: &str);
    fn notify_failure(&mut self, message: &str);
}

/// Lower-case file name of a path. 路径的小写文件名。
fn exe_name(path: &str) -> String {
    path.rsplit(['\\', '/']).next().unwrap_or(path).to_lowercase()
}

fn normalized_url(url: &str) -> String {
    if url.get(..7).is_some_and(|p| p.eq_ignore_ascii_case("http://"))
        || url.get(..8).is_some_and(|p| p.eq_ignore_ascii_case("https://"))
    {
        url.to_string()
    } else {
        format!("https://{url}")
    }
}

#[derive(Default)]
pub struct Engine {
    is_dead: bool,
    triggered: bool,
    waiting_for_release: bool,
    played_in_foreground: bool,
    last_manual_focus: Option<bool>,
    previous_buy_phase: Option<bool>,
    previous_live_phase: Option<bool>,
    last_manual_round_update: Option<Instant>,
    restore_pending: bool,
    media_toggled: bool,
    switched_config: Option<Config>,
    browser_target: Option<String>,
    opened_url: Option<String>,
    target_opened: bool,
    return_timer_active: bool,
    manual_return_pending: bool,
    last_return_trace: String,
    /// How many more times to look for sound before pressing play.
    /// 按下播放键之前，还要再检查几次是否有声音。
    media_checks_left: u8,
    pause_recheck: Option<String>,
    pause_recheck_armed: bool,
    selected_window: Option<WindowSel>,
}

/// Only for programs without direct media control: sound is checked this many times, this far
/// apart, before the play/pause key is pressed, because the key is a toggle and must not be
/// pressed while something is already playing.
/// 仅用于不支持直接媒体控制的程序：按这个间隔检查这么多次是否有声音，之后才按播放/暂停键。
/// 因为这个键是开关，已经在播放时不能按。
const MEDIA_CHECKS: u8 = 4;
const MEDIA_CHECK_INTERVAL_MS: u32 = 250;
const MAX_ROUND_DATA_GAP: Duration = Duration::from_secs(30);

impl Engine {
    fn pending(&self) -> bool {
        self.triggered || self.restore_pending || self.media_toggled
    }

    fn cancel_switch_out(&mut self) {
        if self.switched_config.is_none() {
            self.triggered = false;
            self.restore_pending = false;
            self.waiting_for_release = false;
        }
    }

    fn app_exe(cfg: &Config, p: &mut dyn Platform) -> Option<String> {
        if cfg.target_type == TargetType::App && !cfg.app.is_empty() {
            Some(p.app_exe_name(&cfg.app)).filter(|name| !name.is_empty())
        } else {
            None
        }
    }

    fn can_use_media_key(cfg: &Config, exe: Option<&str>) -> bool {
        cfg.target_type != TargetType::Url
            && exe.is_some_and(|e| e.ends_with(".exe") && !crate::win::is_browser_exe(e))
    }

    /// Reacts immediately when enabled/mode changes in the UI or tray menu.
    /// 界面或托盘菜单修改启用状态或切屏模式时立即响应。
    pub fn on_config_changed(&mut self, cfg: &Config, p: &mut dyn Platform) {
        if !cfg.enabled {
            self.pause_recheck = None;
            self.pause_recheck_armed = false;
            if self.manual_return_pending {
                self.manual_return_pending = false;
                self.return_timer_active = false;
                p.stop_return_timer();
            }
            self.cancel_switch_out();
            if self.pending() {
                self.restore_context(cfg, p);
            }
        } else if !cfg.auto_switch_out {
            self.cancel_switch_out();
        } else if self.manual_return_pending {
            self.manual_return_pending = false;
            self.return_timer_active = false;
            p.stop_return_timer();
        }
    }

    pub fn on_snapshot(&mut self, s: &Snapshot, cfg: &Config, p: &mut dyn Platform) {
        if !cfg.auto_switch_out {
            self.cancel_switch_out();
        }
        let active = cfg.enabled && s.has_player && !s.observing && s.health > 0 && s.map_phase == "live";
        let intermission = cfg.enabled && s.has_player && s.map_phase == "intermission";
        let keep_manual_round = (!cfg.auto_switch_out && cfg.enabled && s.has_player && s.map_phase == "live") || intermission;
        let foreground = active && p.game_in_front();
        if crate::log::enabled() && cfg.enabled && !cfg.auto_switch_out {
            let trace = format!(
                "return-only state: round={:?} map={:?} player={} observing={} alive={} active={} game_in_front={} pending={} delay={}s",
                s.round_phase, s.map_phase, s.has_player, s.observing, s.health > 0,
                active, p.game_in_front(), self.manual_return_pending, cfg.return_delay,
            );
            if self.last_return_trace != trace {
                crate::log::write(&trace);
                self.last_return_trace = trace;
            }
        }
        if self.manual_return_pending && (!active || cfg.auto_switch_out || foreground || s.round_phase == "over") {
            self.manual_return_pending = false;
            self.return_timer_active = false;
            p.stop_return_timer();
            crate::log::write("return-only countdown cancelled");
        }
        let recent_round = self.last_manual_round_update
            .is_some_and(|received| received.elapsed() <= MAX_ROUND_DATA_GAP);
        let incomplete_update = cfg.enabled
            && !s.has_player && s.map_phase.is_empty() && s.round_phase.is_empty();
        if !recent_round {
            self.previous_buy_phase = None;
            self.previous_live_phase = None;
        }
        let entered_live = if cfg.enabled && s.has_player && s.map_phase == "intermission" {
            self.previous_live_phase = Some(false);
            false
        } else if cfg.enabled && s.has_player && s.map_phase == "live" && matches!(s.round_phase.as_str(), "freezetime" | "live" | "over") {
            let is_live = s.round_phase == "live";
            self.previous_live_phase.replace(is_live) == Some(false) && is_live
        } else {
            if !(incomplete_update && recent_round) {
                self.previous_live_phase = None;
            }
            false
        };
        if (active || keep_manual_round) && (intermission || matches!(s.round_phase.as_str(), "freezetime" | "live" | "over")) {
            self.last_manual_round_update = Some(Instant::now());
        }
        if (!active && !keep_manual_round) || self.pending() {
            // GSI can omit the entire snapshot between round-over and the next buy phase.
            // 在回合结束和下一次买枪阶段之间，GSI 有时会发出整条空消息。
            if !(incomplete_update && recent_round && !self.pending()) {
                self.played_in_foreground = false;
                self.last_manual_focus = None;
                self.previous_buy_phase = None;
                self.last_manual_round_update = None;
            }
        } else if !active {
            let in_front = p.game_in_front();
            if in_front && self.last_manual_focus == Some(false) {
                self.pause_manual_media(cfg, p);
            }
            self.last_manual_focus = Some(in_front);
            if intermission || matches!(s.round_phase.as_str(), "live" | "over") {
                self.previous_buy_phase = Some(false);
                self.played_in_foreground |= in_front;
            }
        } else if matches!(s.round_phase.as_str(), "freezetime" | "live" | "over") {
            let buy_phase = s.round_phase == "freezetime";
            let entered_buy = self.previous_buy_phase.replace(buy_phase) == Some(false) && buy_phase;
            let can_return = self.played_in_foreground || !cfg.auto_switch_out;
            let buy_return = entered_buy && can_return;
            let live_return = cfg.return_on_live && entered_live && can_return;
            let respawn_return = !cfg.auto_switch_out && self.is_dead && matches!(s.round_phase.as_str(), "live" | "freezetime");
            let auto_return = !foreground && (buy_return || live_return || respawn_return);
            let user_returned = foreground && self.last_manual_focus == Some(false);
            self.last_manual_focus = Some(foreground);
            if !foreground && live_return {
                if self.manual_return_pending || self.return_timer_active {
                    self.manual_return_pending = false;
                    self.return_timer_active = false;
                    p.stop_return_timer();
                }
                self.finish_manual_return(cfg, p);
            } else if auto_return && !self.manual_return_pending {
                if cfg.auto_switch_out || cfg.return_delay == 0 {
                    self.finish_manual_return(cfg, p);
                } else {
                    self.manual_return_pending = true;
                }
            } else if user_returned {
                self.pause_manual_media(cfg, p);
            }
            if self.manual_return_pending && !self.return_timer_active {
                if cfg.return_delay == 0 {
                    self.manual_return_pending = false;
                    self.finish_manual_return(cfg, p);
                } else {
                    self.return_timer_active = true;
                    p.start_return_timer(cfg.return_delay * 1000);
                }
            }
            if if cfg.return_on_live { entered_live } else { entered_buy } {
                self.played_in_foreground = false;
            }
            self.played_in_foreground |= foreground;
        }
        if !cfg.enabled {
            if self.pending() {
                self.restore_context(cfg, p);
            }
            return;
        }
        if self.waiting_for_release && (!s.has_player || (!s.observing && s.health > 0)) {
            self.cancel_switch_out();
        }
        if !s.has_player {
            self.cancel_switch_out();
            if !(incomplete_update && recent_round && !self.pending()) {
                self.is_dead = false;
            }
            return;
        }

        if !s.observing && s.health == 0 && !self.is_dead {
            self.pause_recheck = None;
            self.pause_recheck_armed = false;
            self.waiting_for_release = false;
            self.is_dead = true;
            if cfg.auto_switch_out {
                self.triggered = true;
                self.restore_pending = true;
                p.schedule_switch_out(if cfg.delay > 0 { cfg.delay * 1000 } else { 100 });
            }
        } else if !s.observing && s.health > 0 && self.is_dead && s.map_phase != "intermission" {
            // Unlike the original, a spectated teammate's health does not clear the flag.
            // 与原版不同：观战队友的血量不会清除这个标志。
            self.is_dead = false;
        }

        if self.should_restore(s) {
            self.schedule_return(s, entered_live, cfg, p);
        } else if self.return_timer_active && !self.manual_return_pending {
            self.return_timer_active = false;
            p.stop_return_timer();
        }
    }

    fn should_restore(&self, s: &Snapshot) -> bool {
        if !self.pending() || s.observing || s.map_phase == "intermission" {
            return false;
        }
        s.health > 0 && matches!(s.round_phase.as_str(), "freezetime" | "" | "live")
    }

    fn record_round_phase(&mut self, s: &Snapshot) {
        if matches!(s.round_phase.as_str(), "freezetime" | "live" | "over") {
            self.previous_buy_phase = Some(s.round_phase == "freezetime");
            self.last_manual_round_update = Some(Instant::now());
        }
    }

    fn schedule_return(&mut self, s: &Snapshot, entered_live: bool, cfg: &Config, p: &mut dyn Platform) {
        self.record_round_phase(s);
        if cfg.return_on_live && entered_live {
            self.restore_context(cfg, p);
            return;
        }
        if self.return_timer_active {
            return;
        }
        if cfg.return_delay > 0 {
            // A switch-out still waiting for its delay must not run after respawn.
            // 复活后不再执行尚未到时的延迟切出。
            self.triggered = false;
            self.restore_pending = true;
            self.return_timer_active = true;
            p.start_return_timer(cfg.return_delay * 1000);
        } else {
            self.restore_context(cfg, p);
        }
    }

    pub fn on_return_timer(&mut self, cfg: &Config, p: &mut dyn Platform) {
        if !self.return_timer_active {
            return;
        }
        if self.manual_return_pending {
            crate::log::write("return-only countdown elapsed");
            self.return_timer_active = false;
            self.manual_return_pending = false;
            if cfg.enabled && !cfg.auto_switch_out && !p.game_in_front() {
                self.finish_manual_return(cfg, p);
            }
        } else {
            self.restore_context(cfg, p);
        }
    }

    fn finish_manual_return(&mut self, cfg: &Config, p: &mut dyn Platform) {
        self.last_manual_focus = Some(true);
        p.restore_game_now();
        crate::log::write(&format!("manual return attempted; CS2 in foreground: {}", p.game_in_front()));
        self.pause_manual_media(cfg, p);
    }

    fn pause_manual_media(&mut self, cfg: &Config, p: &mut dyn Platform) {
        if cfg.action != Action::Pause {
            return;
        }
        let target = match cfg.target_type {
            TargetType::Window => cfg.window.as_ref().map(|w| exe_name(&w.path)).filter(|e| !e.is_empty()),
            TargetType::Url => (!cfg.url.is_empty()).then(|| normalized_url(&cfg.url)).and_then(|url| p.browser_exe(&url)),
            TargetType::App => Self::app_exe(cfg, p),
        };
        if let Some(exe) = target {
            let handled = p.media_command(false, Some(&exe));
            if cfg.target_type == TargetType::Url || crate::win::is_browser_exe(&exe) {
                self.pause_recheck = Some(exe);
                self.pause_recheck_armed = true;
                p.schedule_media_check(500);
            } else if !handled && Self::can_use_media_key(cfg, Some(&exe)) && p.is_audio_playing(Some(&exe)) {
                p.send_media_key();
            }
        }
    }

    /// The return delay changed in settings: restart the countdown on the next message.
    /// 设置中的切回延迟改变：下一条消息到来时重新计时。
    pub fn on_return_delay_changed(&mut self, p: &mut dyn Platform) {
        if self.return_timer_active {
            self.return_timer_active = false;
            p.stop_return_timer();
        }
    }

    fn restore_context(&mut self, _cfg: &Config, p: &mut dyn Platform) {
        if self.return_timer_active {
            self.return_timer_active = false;
            p.stop_return_timer();
        }
        self.triggered = false;
        self.restore_pending = false;
        self.media_checks_left = 0;

        let Some(cfg) = self.switched_config.take() else { return };
        let cfg = &cfg;
        match (cfg.target_type, cfg.action) {
            (TargetType::Window, Action::Close) if self.target_opened => {
                if let Some(selected) = self.selected_window.clone() {
                    match p.resolve_window(&selected, false) {
                        Ok(Some(window)) => p.close_window(&window),
                        Ok(None) => {}
                        Err(()) => p.notify_failure("无法关闭所选窗口，请手动关闭。"),
                    }
                }
            }
            (TargetType::Window, Action::Pause) if self.media_toggled => {
                // Pause only if it is still playing, so a video the user paused by hand is not resumed.
                // 只有仍在播放时才暂停，避免把用户手动暂停的视频重新播放。
                let exe = self.media_exe(cfg, p);
                if !p.media_command(false, exe.as_deref()) && Self::can_use_media_key(cfg, exe.as_deref()) && p.is_audio_playing(exe.as_deref()) {
                    p.send_media_key();
                }
            }
            (TargetType::Window, _) => {}
            (TargetType::Url, Action::Close) => {
                if let Some(exe) = &self.browser_target {
                    p.kill_app(exe);
                }
                p.kill_browsers();
                self.opened_url = None;
            }
            (TargetType::App, Action::Close) => {
                if let Some(exe) = Self::app_exe(cfg, p) {
                    if self.browser_target.as_deref() == Some(exe.as_str()) {
                        self.opened_url = None;
                    }
                    p.kill_app(&exe);
                }
            }
            (_, Action::Pause) => {
                let exe = self.media_exe(cfg, p);
                if self.media_toggled && exe.is_some() && !p.media_command(false, exe.as_deref()) && Self::can_use_media_key(cfg, exe.as_deref()) && p.is_audio_playing(exe.as_deref()) {
                    p.send_media_key();
                }
                if cfg.target_type == TargetType::Url || exe.as_deref().is_some_and(|e| e.ends_with(".exe")) {
                    p.minimize_browser(exe.as_deref());
                }
            }
            (_, Action::None) => {}
        }

        p.schedule_restore_game();
        self.played_in_foreground = true;
        self.last_manual_focus = Some(true);
        if self.media_toggled && cfg.action == Action::Pause {
            self.pause_recheck = self.media_exe(cfg, p).filter(|exe| cfg.target_type == TargetType::Url || crate::win::is_browser_exe(exe));
            self.pause_recheck_armed = false;
        } else {
            self.pause_recheck = None;
            self.pause_recheck_armed = false;
        }
        self.media_toggled = false;
        self.target_opened = false;
    }

    pub fn on_restore_timer(&mut self, p: &mut dyn Platform) {
        if self.triggered || self.switched_config.is_some() {
            return;
        }
        p.restore_game_now();
        if self.pause_recheck.is_some() {
            self.pause_recheck_armed = true;
            p.schedule_media_check(500);
        }
    }

    fn ready_to_leave(&mut self, p: &mut dyn Platform) -> bool {
        self.waiting_for_release = !p.prepare_input_switch();
        if self.waiting_for_release {
            p.poll_release();
        }
        !self.waiting_for_release
    }

    /// Runs when the switch-out delay has elapsed.
    /// 切出延迟结束时执行。
    pub fn on_switch_out_timer(&mut self, cfg: &Config, p: &mut dyn Platform) {
        // Cancelled if the player already respawned during the delay.
        // 如果延迟期间玩家已经复活，则取消切屏。
        if !self.triggered || !cfg.enabled || !cfg.auto_switch_out {
            self.cancel_switch_out();
            return;
        }
        if self.waiting_for_release && p.input_held() {
            p.poll_release();
            return;
        }

        if cfg.target_type == TargetType::Window {
            let resolved = match &cfg.window {
                Some(sel) => p.resolve_window(sel, true),
                None => Ok(None),
            };
            match resolved {
                Ok(Some(window)) => {
                    if !self.ready_to_leave(p) {
                        return;
                    }
                    p.minimize_game();
                    if p.activate_window(&window) {
                        self.target_opened = true;
                        self.selected_window = Some(window);
                        self.switched_config = Some(cfg.clone());
                        if cfg.action == Action::Pause {
                            self.start_media(cfg, p);
                        }
                    } else {
                        self.cancel_switch_out();
                        p.restore_game_now();
                        p.notify_failure("Windows 未允许切换到所选应用，请重试。");
                    }
                }
                Ok(None) => {
                    self.cancel_switch_out();
                    self.selected_window = None;
                    p.notify_failure("所选应用已关闭或有多个同名窗口，请在设置中重新选择。");
                }
                Err(()) => {
                    self.cancel_switch_out();
                    p.restore_game_now();
                    p.notify_failure("无法读取应用窗口，请重新选择应用。");
                }
            }
            return;
        }

        if !self.ready_to_leave(p) {
            return;
        }
        p.minimize_game();

        if cfg.target_type == TargetType::App {
            if cfg.app.is_empty() || !p.launch_app(&cfg.app) {
                self.cancel_switch_out();
                p.restore_game_now();
                return;
            }
        } else {
            if cfg.url.is_empty() {
                self.cancel_switch_out();
                p.restore_game_now();
                return;
            }
            let url = normalized_url(&cfg.url);
            // Open the page once; afterwards only bring the browser forward, so tabs do not pile up.
            // 网页只打开一次；之后只把浏览器调到前台，避免标签页越开越多。
            let browser = p.browser_exe(&url);
            if self.opened_url.as_deref() != Some(url.as_str())
                || browser != self.browser_target
                || !browser.as_deref().is_some_and(|exe| p.activate_browser(exe))
            {
                if !p.open_url(&url) {
                    self.cancel_switch_out();
                    p.restore_game_now();
                    return;
                }
                self.opened_url = Some(url);
            }
            self.browser_target = browser;
        }

        self.switched_config = Some(cfg.clone());
        if cfg.action == Action::Pause {
            self.start_media(cfg, p);
        }
    }

    /// The program whose media is controlled; None means any browser.
    /// 被控制媒体的程序；None 表示任意浏览器。
    fn media_exe(&self, cfg: &Config, p: &mut dyn Platform) -> Option<String> {
        match cfg.target_type {
            TargetType::Window => self.selected_window.as_ref().map(|w| exe_name(&w.path)).filter(|e| !e.is_empty()),
            TargetType::Url => self.browser_target.clone(),
            _ => Self::app_exe(cfg, p),
        }
    }

    fn start_media(&mut self, cfg: &Config, p: &mut dyn Platform) {
        self.media_toggled = true;
        let exe = self.media_exe(cfg, p);
        // Preferred: tell the program to play, at once and without guessing.
        // 首选：直接让该程序播放，立即生效，无需猜测。
        let handled = exe.as_deref().is_some_and(|e| p.media_command(true, Some(e)));
        if handled || !Self::can_use_media_key(cfg, exe.as_deref()) {
            return;
        }
        // Otherwise fall back to the play/pause key, after checking nothing is playing.
        // 否则退回到播放/暂停键，按之前先确认没有在播放。
        self.media_checks_left = MEDIA_CHECKS;
        p.schedule_media_check(MEDIA_CHECK_INTERVAL_MS);
    }

    /// Runs a little after switching out: presses play only if nothing started by itself.
    /// The media key is a toggle, so it must never be pressed while something is playing.
    /// 切出后稍等片刻执行：只有媒体没有自己开始播放时才按播放键。
    /// 媒体键是开关，所以正在播放时绝不能按。
    pub fn on_media_check_timer(&mut self, cfg: &Config, p: &mut dyn Platform) {
        if self.pause_recheck_armed {
            self.pause_recheck_armed = false;
            if let Some(exe) = self.pause_recheck.take() {
                if cfg.enabled && cfg.action == Action::Pause && p.game_in_front() {
                    p.media_command(false, Some(&exe));
                }
            }
            return;
        }
        if self.media_checks_left == 0 {
            return;
        }
        if !cfg.enabled || self.switched_config.is_none() {
            self.media_checks_left = 0;
            return;
        }
        let active_cfg = self.switched_config.as_ref().unwrap_or(cfg);
        let exe = self.media_exe(active_cfg, p);
        if p.is_audio_playing(exe.as_deref()) {
            self.media_checks_left = 0;
            return;
        }
        self.media_checks_left -= 1;
        if self.media_checks_left == 0 {
            p.send_media_key();
        } else {
            p.schedule_media_check(MEDIA_CHECK_INTERVAL_MS);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Mock {
        log: Vec<String>,
        activate_ok: bool,
        window_found: bool,
        audio_playing: bool,
        direct_media: bool,
        away: bool,
        held: bool,
        browser: String,
        app_exe_override: Option<String>,
    }

    impl Platform for Mock {
        fn schedule_switch_out(&mut self, ms: u32) {
            self.log.push(format!("switch_out_in {ms}"));
        }
        fn start_return_timer(&mut self, ms: u32) {
            self.log.push(format!("return_in {ms}"));
        }
        fn stop_return_timer(&mut self) {
            self.log.push("stop_return".into());
        }
        fn schedule_restore_game(&mut self) {
            self.log.push("restore_game".into());
        }
        fn restore_game_now(&mut self) {
            self.log.push("restore_game_now".into());
        }
        fn minimize_game(&mut self) {
            self.log.push("minimize_game".into());
        }
        fn input_held(&self) -> bool { self.held }
        fn poll_release(&mut self) { self.log.push("poll".into()); }
        fn prepare_input_switch(&mut self) -> bool {
            !self.held
        }
        fn resolve_window(&mut self, sel: &WindowSel, _rebind: bool) -> Result<Option<WindowSel>, ()> {
            Ok(self.window_found.then(|| sel.clone()))
        }
        fn activate_window(&mut self, _window: &WindowSel) -> bool {
            self.log.push("activate_window".into());
            self.activate_ok
        }
        fn close_window(&mut self, _window: &WindowSel) {
            self.log.push("close_window".into());
        }
        fn send_media_key(&mut self) {
            self.log.push("media_key".into());
        }
        fn schedule_media_check(&mut self, ms: u32) { self.log.push(format!("media_check_in {ms}")); }
        fn game_in_front(&self) -> bool { !self.away }
        fn media_command(&mut self, play: bool, _exe: Option<&str>) -> bool {
            if self.direct_media {
                self.log.push(if play { "direct_play" } else { "direct_pause" }.into());
            }
            self.direct_media
        }
        fn is_audio_playing(&mut self, _app_exe: Option<&str>) -> bool {
            self.audio_playing
        }
        fn browser_exe(&self, url: &str) -> Option<String> {
            let exe = if self.browser.is_empty() { "msedge.exe" } else { &self.browser };
            url.contains(':').then(|| exe.into())
        }
        fn open_url(&mut self, url: &str) -> bool {
            self.log.push(format!("open_url {url}"));
            true
        }
        fn launch_app(&mut self, path: &str) -> bool {
            self.log.push(format!("launch {path}"));
            true
        }
        fn app_exe_name(&mut self, path: &str) -> String {
            self.app_exe_override.clone().unwrap_or_else(|| path.to_lowercase())
        }
        fn activate_browser(&mut self, exe: &str) -> bool {
            let expected = if self.browser.is_empty() { "msedge.exe" } else { &self.browser };
            assert_eq!(exe, expected);
            self.log.push("activate_browser".into());
            true
        }
        fn minimize_browser(&mut self, app_exe: Option<&str>) {
            self.log.push("minimize_browser".into());
            if app_exe.is_none() {
                self.log.push("minimize_all_browsers".into());
            }
        }
        fn kill_browsers(&mut self) {
            self.log.push("kill_browsers".into());
        }
        fn kill_app(&mut self, exe: &str) {
            self.log.push(format!("kill {exe}"));
        }
        fn notify_failure(&mut self, message: &str) {
            self.log.push(format!("fail {message}"));
        }
    }

    fn snap(health: i64, observing: bool, round: &str, map: &str) -> Snapshot {
        Snapshot { has_player: true, health, observing, round_phase: round.into(), map_phase: map.into() }
    }

    fn window_cfg() -> Config {
        Config {
            window: Some(WindowSel { hwnd: 1, pid: 2, path: "c:\\a.exe".into(), title: "A".into() }),
            delay: 0,
            ..Config::default()
        }
    }

    fn mock() -> Mock {
        Mock { activate_ok: true, window_found: true, ..Mock::default() }
    }

    /// Lets every pending media check run. 让所有待执行的媒体检查都运行完。
    fn media_checks(e: &mut Engine, cfg: &Config, m: &mut Mock) {
        for _ in 0..MEDIA_CHECKS {
            e.on_media_check_timer(cfg, m);
        }
    }

    fn keys(m: &Mock) -> usize {
        m.log.iter().filter(|l| *l == "media_key").count()
    }

    fn has(m: &Mock, entry: &str) -> bool {
        m.log.iter().any(|l| l == entry)
    }

    #[test]
    fn death_switches_out_and_next_round_switches_back() {
        let (mut e, mut m, cfg) = (Engine::default(), mock(), window_cfg());
        e.on_snapshot(&snap(100, false, "live", "live"), &cfg, &mut m);
        assert!(m.log.is_empty());
        e.on_snapshot(&snap(0, false, "live", "live"), &cfg, &mut m);
        assert_eq!(m.log, ["switch_out_in 100"]);
        e.on_switch_out_timer(&cfg, &mut m);
        assert!(has(&m, "minimize_game") && has(&m, "activate_window"));
        // Spectating a living teammate must not switch back. 观战存活的队友不应切回。
        e.on_snapshot(&snap(80, true, "live", "live"), &cfg, &mut m);
        assert!(!has(&m, "restore_game"));
        // Round over, still dead: no switch back. 回合结束但仍死亡：不切回。
        e.on_snapshot(&snap(0, false, "over", "live"), &cfg, &mut m);
        assert!(!has(&m, "restore_game"));
        e.on_snapshot(&snap(100, false, "freezetime", "live"), &cfg, &mut m);
        assert!(has(&m, "restore_game"));
    }

    #[test]
    fn rejected_release_waits_and_respawn_cancels() {
        for respawn in [true, false] {
            let (mut e, mut m, cfg) = (Engine::default(), mock(), window_cfg());
            m.held = true;
            e.on_snapshot(&snap(0, false, "live", "live"), &cfg, &mut m);
            e.on_switch_out_timer(&cfg, &mut m);
            e.on_switch_out_timer(&cfg, &mut m);
            assert!(has(&m, "poll") && !has(&m, "minimize_game"));
            if respawn {
                e.on_snapshot(&snap(100, false, "live", "live"), &cfg, &mut m);
            }
            m.held = false;
            e.on_switch_out_timer(&cfg, &mut m);
            assert_eq!(has(&m, "activate_window"), !respawn);
        }
    }

    #[test]
    fn manual_switch_returns_only_on_next_buy_phase_when_live_fallback_is_off() {
        let (mut e, mut m) = (Engine::default(), mock());
        let cfg = Config { return_on_live: false, ..window_cfg() };
        let buy = snap(100, false, "freezetime", "live");
        let live = snap(100, false, "live", "live");
        e.on_snapshot(&buy, &cfg, &mut m);
        m.away = true;
        e.on_snapshot(&buy, &cfg, &mut m);
        e.on_snapshot(&live, &cfg, &mut m);
        assert!(m.log.is_empty());
        e.on_snapshot(&buy, &cfg, &mut m);
        e.on_snapshot(&buy, &cfg, &mut m);
        assert_eq!(m.log, ["restore_game_now"]);
    }

    #[test]
    fn manual_returns_pause_selected_browser_only_once_per_return() {
        for at_buy in [true, false] {
            let (mut e, mut m, mut cfg) = (Engine::default(), mock(), window_cfg());
            cfg.window.as_mut().unwrap().path = "msedge.exe".into();
            cfg.action = Action::Pause;
            m.direct_media = true;
            let live = snap(100, false, "live", "live");
            e.on_snapshot(&live, &cfg, &mut m);
            m.away = true;
            e.on_snapshot(&live, &cfg, &mut m);
            m.away = at_buy;
            let next = snap(100, false, if at_buy { "freezetime" } else { "live" }, "live");
            e.on_snapshot(&next, &cfg, &mut m);
            m.away = false;
            e.on_snapshot(&next, &cfg, &mut m);
            assert_eq!(e.pause_recheck.as_deref(), Some("msedge.exe"));
            assert_eq!(m.log.iter().filter(|s| *s == "direct_pause").count(), 1);
            assert_eq!(has(&m, "restore_game_now"), at_buy);
        }
    }

    #[test]
    fn manual_only_survives_death_and_reviewing_a_teammate() {
        let (mut e, mut m, mut cfg) = (Engine::default(), mock(), window_cfg());
        cfg.auto_switch_out = false;
        e.on_snapshot(&snap(100, false, "live", "live"), &cfg, &mut m);
        e.on_snapshot(&snap(0, false, "live", "live"), &cfg, &mut m);
        m.away = true;
        e.on_snapshot(&snap(100, true, "over", "live"), &cfg, &mut m);
        assert!(m.log.is_empty());
        e.on_snapshot(&snap(100, false, "freezetime", "live"), &cfg, &mut m);
        assert_eq!(m.log, ["restore_game_now"]);
    }

    #[test]
    fn return_only_honors_delay_across_round_phases() {
        for respawn in [false, true] {
            let cfg = Config { auto_switch_out: false, return_delay: 5, return_on_live: respawn, ..window_cfg() };
            let (mut e, mut m) = (Engine::default(), mock());
            m.away = true;
            let live = snap(100, false, "live", "live");
            let previous = if respawn { snap(0, false, "live", "live") } else { live.clone() };
            let trigger = if respawn { live.clone() } else { snap(100, false, "freezetime", "live") };
            e.on_snapshot(&previous, &cfg, &mut m);
            e.on_snapshot(&trigger, &cfg, &mut m);
            e.on_snapshot(&live, &cfg, &mut m);
            assert_eq!(m.log, ["return_in 5000"]);
            e.on_return_timer(&cfg, &mut m);
            assert!(has(&m, "restore_game_now"));
        }
    }

    #[test]
    fn return_only_cancels_delay_if_player_returns_or_leaves() {
        let cfg = Config { auto_switch_out: false, return_delay: 5, ..window_cfg() };
        for returns_manually in [true, false] {
            let (mut e, mut m) = (Engine::default(), mock());
            m.away = true;
            e.on_snapshot(&snap(100, false, "live", "live"), &cfg, &mut m);
            e.on_snapshot(&snap(100, false, "freezetime", "live"), &cfg, &mut m);
            assert_eq!(m.log, ["return_in 5000"]);
            m.away = !returns_manually;
            let next = if returns_manually { snap(100, false, "live", "live") } else { Snapshot::default() };
            e.on_snapshot(&next, &cfg, &mut m);
            e.on_return_timer(&cfg, &mut m);
            assert_eq!(m.log, ["return_in 5000", "stop_return"]);
        }
    }

    #[test]
    fn return_only_preserves_round_over_across_empty_update() {
        for delay in [0, 5] {
            let cfg = Config { auto_switch_out: false, return_delay: delay, ..window_cfg() };
            let (mut e, mut m) = (Engine::default(), mock());
            m.away = true;
            e.on_snapshot(&snap(0, true, "over", "live"), &cfg, &mut m);
            e.on_snapshot(&Snapshot::default(), &cfg, &mut m);
            assert!(m.log.is_empty());
            let buy = snap(100, false, "freezetime", "live");
            e.on_snapshot(&buy, &cfg, &mut m);
            e.on_snapshot(&buy, &cfg, &mut m);
            let expected = if delay == 0 { "restore_game_now" } else { "return_in 5000" };
            assert_eq!(m.log, [expected]);
        }
    }

    #[test]
    fn return_only_handles_unobserved_focus_and_live_respawns() {
        for respawn in [false, true] {
            let (mut e, mut m, mut cfg) = (Engine::default(), mock(), window_cfg());
            cfg.auto_switch_out = false;
            m.away = true;
            e.on_snapshot(&snap(if respawn { 0 } else { 100 }, false, "live", "live"), &cfg, &mut m);
            let alive = snap(100, false, if respawn { "live" } else { "freezetime" }, "live");
            e.on_snapshot(&alive, &cfg, &mut m);
            e.on_snapshot(&alive, &cfg, &mut m);
            assert_eq!(m.log, ["restore_game_now"]);
        }
    }

    #[test]
    fn background_only_game_does_not_take_focus() {
        let (mut e, mut m, cfg) = (Engine::default(), mock(), window_cfg());
        m.away = true;
        e.on_snapshot(&snap(100, false, "live", "live"), &cfg, &mut m);
        e.on_snapshot(&snap(100, false, "freezetime", "live"), &cfg, &mut m);
        assert!(m.log.is_empty());
    }

    #[test]
    fn death_fires_only_once_and_not_while_observing() {
        let (mut e, mut m, cfg) = (Engine::default(), mock(), window_cfg());
        e.on_snapshot(&snap(0, true, "live", "live"), &cfg, &mut m);
        assert!(m.log.is_empty());
        e.on_snapshot(&snap(0, false, "live", "live"), &cfg, &mut m);
        e.on_snapshot(&snap(0, false, "live", "live"), &cfg, &mut m);
        e.on_snapshot(&snap(90, true, "live", "live"), &cfg, &mut m);
        e.on_snapshot(&snap(0, false, "live", "live"), &cfg, &mut m);
        assert_eq!(m.log.iter().filter(|l| l.starts_with("switch_out_in")).count(), 1);
    }

    #[test]
    fn halftime_does_not_switch_back() {
        let (mut e, mut m, cfg) = (Engine::default(), mock(), window_cfg());
        e.on_snapshot(&snap(0, false, "live", "live"), &cfg, &mut m);
        e.on_switch_out_timer(&cfg, &mut m);
        e.on_snapshot(&snap(100, false, "freezetime", "intermission"), &cfg, &mut m);
        assert!(!has(&m, "restore_game"));
        e.on_snapshot(&snap(100, false, "freezetime", "live"), &cfg, &mut m);
        assert!(has(&m, "restore_game"));
    }

    #[test]
    fn respawn_during_out_delay_cancels_the_switch() {
        let (mut e, mut m) = (Engine::default(), mock());
        let cfg = Config { delay: 5, return_delay: 2, ..window_cfg() };
        e.on_snapshot(&snap(0, false, "live", "live"), &cfg, &mut m);
        assert_eq!(m.log, ["switch_out_in 5000"]);
        e.on_snapshot(&snap(100, false, "live", "live"), &cfg, &mut m);
        assert!(has(&m, "return_in 2000"));
        e.on_switch_out_timer(&cfg, &mut m);
        assert!(!has(&m, "minimize_game"));
    }

    #[test]
    fn return_delay_restarts_when_conditions_break() {
        let (mut e, mut m) = (Engine::default(), mock());
        let cfg = Config { return_delay: 3, ..window_cfg() };
        e.on_snapshot(&snap(0, false, "live", "live"), &cfg, &mut m);
        e.on_switch_out_timer(&cfg, &mut m);
        e.on_snapshot(&snap(100, false, "freezetime", "live"), &cfg, &mut m);
        e.on_snapshot(&snap(100, false, "freezetime", "live"), &cfg, &mut m);
        assert_eq!(m.log.iter().filter(|l| *l == "return_in 3000").count(), 1);
        e.on_snapshot(&snap(100, true, "freezetime", "live"), &cfg, &mut m);
        assert!(has(&m, "stop_return"));
        e.on_snapshot(&snap(100, false, "freezetime", "live"), &cfg, &mut m);
        assert_eq!(m.log.iter().filter(|l| *l == "return_in 3000").count(), 2);
        e.on_return_timer(&cfg, &mut m);
        assert!(has(&m, "restore_game"));
    }

    #[test]
    fn cancelled_switch_cannot_close_an_existing_target() {
        for target_type in [TargetType::Url, TargetType::App] {
            let cfg = Config { target_type, action: Action::Close, app: "player.exe".into(), ..Config::default() };
            let (mut e, mut m) = (Engine::default(), mock());
            e.on_snapshot(&snap(0, false, "live", "live"), &cfg, &mut m);
            e.on_snapshot(&snap(100, false, "live", "live"), &cfg, &mut m);
            assert!(!m.log.iter().any(|entry| entry.starts_with("kill")));
        }
    }

    #[test]
    fn missing_window_reports_failure_without_minimizing() {
        let (mut e, mut m, cfg) = (Engine::default(), Mock::default(), window_cfg());
        e.on_snapshot(&snap(0, false, "live", "live"), &cfg, &mut m);
        e.on_switch_out_timer(&cfg, &mut m);
        assert!(!has(&m, "minimize_game"));
        assert!(m.log.iter().any(|l| l.starts_with("fail ")));
    }

    #[test]
    fn close_action_closes_the_selected_window() {
        let (mut e, mut m) = (Engine::default(), mock());
        let cfg = Config { action: Action::Close, ..window_cfg() };
        e.on_snapshot(&snap(0, false, "live", "live"), &cfg, &mut m);
        e.on_switch_out_timer(&cfg, &mut m);
        e.on_snapshot(&snap(100, false, "live", "live"), &cfg, &mut m);
        assert!(has(&m, "close_window") && has(&m, "restore_game"));
    }

    #[test]
    fn media_plays_on_switch_out_and_pauses_on_return() {
        let (mut e, mut m) = (Engine::default(), mock());
        let cfg = Config { action: Action::Pause, ..window_cfg() };
        e.on_snapshot(&snap(0, false, "live", "live"), &cfg, &mut m);
        e.on_switch_out_timer(&cfg, &mut m);
        // Not at once: the media gets a moment to start by itself. 不是立刻：先给媒体一点时间自己开始。
        assert_eq!(keys(&m), 0);
        media_checks(&mut e, &cfg, &mut m);
        assert_eq!(keys(&m), 1);
        m.audio_playing = true;
        e.on_snapshot(&snap(100, false, "freezetime", "live"), &cfg, &mut m);
        assert_eq!(keys(&m), 2);
    }

    #[test]
    fn direct_media_control_is_used_at_once_and_without_the_key() {
        let (mut e, mut m) = (Engine::default(), mock());
        m.direct_media = true;
        let cfg = Config { action: Action::Pause, ..window_cfg() };
        e.on_snapshot(&snap(0, false, "live", "live"), &cfg, &mut m);
        e.on_switch_out_timer(&cfg, &mut m);
        assert!(has(&m, "direct_play"));
        media_checks(&mut e, &cfg, &mut m);
        e.on_snapshot(&snap(100, false, "freezetime", "live"), &cfg, &mut m);
        assert!(has(&m, "direct_pause") && keys(&m) == 0);
    }

    #[test]
    fn browser_pause_rechecks_once_and_new_death_cancels_it() {
        for die_again in [false, true] {
            let (mut e, mut m, mut cfg) = (Engine::default(), mock(), window_cfg());
            cfg.window.as_mut().unwrap().path = "msedge.exe".into();
            cfg.action = Action::Pause;
            m.direct_media = true;
            e.on_snapshot(&snap(0, false, "live", "live"), &cfg, &mut m);
            e.on_switch_out_timer(&cfg, &mut m);
            e.on_snapshot(&snap(100, false, "live", "live"), &cfg, &mut m);
            // A stray media-check timer before restore_game_now must not consume pause_recheck.
            // 在 restore_game_now 之前触发的残留媒体检查定时器不应提前消耗掉 pause_recheck。
            e.on_media_check_timer(&cfg, &mut m);
            assert!(!has(&m, "media_check_in 500"));
            e.on_restore_timer(&mut m);
            assert!(has(&m, "media_check_in 500"));
            if die_again {
                e.on_snapshot(&snap(0, false, "live", "live"), &cfg, &mut m);
            }
            media_checks(&mut e, &cfg, &mut m);
            assert_eq!(m.log.iter().filter(|x| x.as_str() == "direct_pause").count(), if die_again { 1 } else { 2 });
            assert_eq!(keys(&m), 0);
        }
    }

    #[test]
    fn media_that_resumes_by_itself_is_left_alone() {
        let (mut e, mut m) = (Engine::default(), mock());
        let cfg = Config { action: Action::Pause, ..window_cfg() };
        e.on_snapshot(&snap(0, false, "live", "live"), &cfg, &mut m);
        e.on_switch_out_timer(&cfg, &mut m);
        e.on_media_check_timer(&cfg, &mut m);
        m.audio_playing = true;
        media_checks(&mut e, &cfg, &mut m);
        assert_eq!(keys(&m), 0);
    }

    #[test]
    fn respawn_before_the_media_check_presses_nothing() {
        let (mut e, mut m) = (Engine::default(), mock());
        let cfg = Config { action: Action::Pause, ..window_cfg() };
        e.on_snapshot(&snap(0, false, "live", "live"), &cfg, &mut m);
        e.on_switch_out_timer(&cfg, &mut m);
        e.on_snapshot(&snap(100, false, "freezetime", "live"), &cfg, &mut m);
        media_checks(&mut e, &cfg, &mut m);
        assert_eq!(keys(&m), 0);
    }

    #[test]
    fn media_key_is_not_pressed_when_it_would_do_the_opposite() {
        // Already playing at death: no key. Paused by hand before return: no key.
        // 死亡时已在播放：不按键。切回前被手动暂停：不按键。
        let (mut e, mut m) = (Engine::default(), mock());
        let cfg = Config { action: Action::Pause, ..window_cfg() };
        m.audio_playing = true;
        e.on_snapshot(&snap(0, false, "live", "live"), &cfg, &mut m);
        e.on_switch_out_timer(&cfg, &mut m);
        media_checks(&mut e, &cfg, &mut m);
        m.audio_playing = false;
        e.on_snapshot(&snap(100, false, "freezetime", "live"), &cfg, &mut m);
        assert!(!has(&m, "media_key") && has(&m, "restore_game"));
    }

    #[test]
    fn url_opens_once_then_reuses_the_browser() {
        let (mut e, mut m) = (Engine::default(), mock());
        let cfg = Config { target_type: TargetType::Url, url: "example.com".into(), action: Action::Pause, ..Config::default() };
        for _ in 0..2 {
            e.on_snapshot(&snap(0, false, "live", "live"), &cfg, &mut m);
            e.on_switch_out_timer(&cfg, &mut m);
            media_checks(&mut e, &cfg, &mut m);
            e.on_snapshot(&snap(100, false, "freezetime", "live"), &cfg, &mut m);
        }
        assert_eq!(m.log.iter().filter(|l| *l == "open_url https://example.com").count(), 1);
        assert!(has(&m, "activate_browser") && has(&m, "minimize_browser"));
        assert_eq!(keys(&m), 0);
    }

    #[test]
    fn disabling_while_switched_out_restores_the_game() {
        let (mut e, mut m, mut cfg) = (Engine::default(), mock(), window_cfg());
        e.on_snapshot(&snap(0, false, "live", "live"), &cfg, &mut m);
        e.on_switch_out_timer(&cfg, &mut m);
        cfg.enabled = false;
        e.on_snapshot(&snap(0, false, "live", "live"), &cfg, &mut m);
        assert!(has(&m, "restore_game"));
    }

    #[test]
    fn schemeless_url_still_pauses_browser_on_manual_return() {
        let (mut e, mut m) = (Engine::default(), mock());
        m.direct_media = true;
        let cfg = Config {
            auto_switch_out: false,
            target_type: TargetType::Url,
            url: "www.bilibili.com".into(),
            action: Action::Pause,
            ..Config::default()
        };
        e.on_snapshot(&snap(100, false, "live", "live"), &cfg, &mut m);
        m.away = true;
        e.on_snapshot(&snap(100, false, "freezetime", "live"), &cfg, &mut m);
        assert!(has(&m, "restore_game_now") && has(&m, "direct_pause"));
        assert_eq!(e.pause_recheck.as_deref(), Some("msedge.exe"));
    }

    #[test]
    fn failed_switch_out_clears_pending_state() {
        let (mut e, mut m) = (Engine::default(), Mock::default());
        let cfg = Config { return_delay: 3, ..window_cfg() };
        e.on_snapshot(&snap(0, false, "live", "live"), &cfg, &mut m);
        e.on_switch_out_timer(&cfg, &mut m);
        assert!(!e.pending());
        e.on_snapshot(&snap(100, false, "freezetime", "live"), &cfg, &mut m);
        assert!(!has(&m, "return_in 3000"));
    }

    #[test]
    fn switching_to_return_only_during_out_delay_keeps_return_only_working() {
        let (mut e, mut m, mut cfg) = (Engine::default(), mock(), window_cfg());
        e.on_snapshot(&snap(0, false, "live", "live"), &cfg, &mut m);
        cfg.auto_switch_out = false;
        e.on_switch_out_timer(&cfg, &mut m);
        assert!(!e.pending());
        m.away = true;
        e.on_snapshot(&snap(0, false, "over", "live"), &cfg, &mut m);
        e.on_snapshot(&snap(100, false, "freezetime", "live"), &cfg, &mut m);
        assert!(has(&m, "restore_game_now"));
    }

    #[test]
    fn leaving_match_during_out_delay_cancels_switch_out() {
        let (mut e, mut m, cfg) = (Engine::default(), mock(), window_cfg());
        e.on_snapshot(&snap(0, false, "live", "live"), &cfg, &mut m);
        e.on_snapshot(&Snapshot::default(), &cfg, &mut m);
        e.on_switch_out_timer(&cfg, &mut m);
        assert!(!has(&m, "minimize_game") && !e.pending());
    }

    #[test]
    fn respawn_while_waiting_for_release_clears_pending_even_in_round_over() {
        let (mut e, mut m, cfg) = (Engine::default(), mock(), window_cfg());
        m.held = true;
        e.on_snapshot(&snap(0, false, "live", "live"), &cfg, &mut m);
        e.on_switch_out_timer(&cfg, &mut m);
        e.on_snapshot(&snap(100, false, "over", "live"), &cfg, &mut m);
        assert!(!e.pending());
    }

    #[test]
    fn uppercase_url_scheme_is_not_prefixed_again() {
        let (mut e, mut m) = (Engine::default(), mock());
        let cfg = Config { target_type: TargetType::Url, url: "HTTPS://example.com".into(), ..Config::default() };
        e.on_snapshot(&snap(0, false, "live", "live"), &cfg, &mut m);
        e.on_switch_out_timer(&cfg, &mut m);
        assert!(has(&m, "open_url HTTPS://example.com"));
    }

    #[test]
    fn return_only_switches_back_after_halftime() {
        // Both dying in round 12 and surviving round 12 must wait out halftime and return on round 13.
        // 无论上半场最后一局阵亡还是存活，都应跳过半场过场并在下半场手枪局自动切回。
        for died_before_halftime in [true, false] {
            let cfg = Config { auto_switch_out: false, ..window_cfg() };
            let (mut e, mut m) = (Engine::default(), mock());
            e.on_snapshot(&snap(100, false, "live", "live"), &cfg, &mut m);
            if died_before_halftime {
                e.on_snapshot(&snap(0, false, "live", "live"), &cfg, &mut m);
            } else {
                e.on_snapshot(&snap(100, false, "over", "live"), &cfg, &mut m);
            }
            m.away = true;
            e.on_snapshot(&snap(100, false, "freezetime", "intermission"), &cfg, &mut m);
            assert!(!has(&m, "restore_game_now"));
            e.on_snapshot(&snap(100, false, "freezetime", "live"), &cfg, &mut m);
            assert_eq!(m.log, ["restore_game_now"]);
        }
    }

    #[test]
    fn switching_to_return_only_during_out_delay_returns_before_out_timer_fires() {
        let (mut e, mut m) = (Engine::default(), mock());
        let mut cfg = Config { delay: 10, ..window_cfg() };
        e.on_snapshot(&snap(0, false, "live", "live"), &cfg, &mut m);
        m.log.clear();
        cfg.auto_switch_out = false;
        m.away = true;
        e.on_snapshot(&snap(0, false, "over", "live"), &cfg, &mut m);
        e.on_snapshot(&snap(100, false, "freezetime", "live"), &cfg, &mut m);
        assert_eq!(m.log, ["restore_game_now"]);
    }

    #[test]
    fn changing_url_opens_the_new_page_once() {
        let (mut e, mut m) = (Engine::default(), mock());
        let mut cfg = Config { target_type: TargetType::Url, url: "example.com".into(), ..Config::default() };
        e.on_snapshot(&snap(0, false, "live", "live"), &cfg, &mut m);
        e.on_switch_out_timer(&cfg, &mut m);
        e.on_snapshot(&snap(100, false, "freezetime", "live"), &cfg, &mut m);
        cfg.url = "bilibili.com".into();
        for _ in 0..2 {
            e.on_snapshot(&snap(0, false, "live", "live"), &cfg, &mut m);
            e.on_switch_out_timer(&cfg, &mut m);
            e.on_snapshot(&snap(100, false, "freezetime", "live"), &cfg, &mut m);
        }
        assert_eq!(m.log.iter().filter(|l| *l == "open_url https://example.com").count(), 1);
        assert_eq!(m.log.iter().filter(|l| *l == "open_url https://bilibili.com").count(), 1);
        assert_eq!(m.log.iter().filter(|l| *l == "activate_browser").count(), 1);
    }

    #[test]
    fn manual_return_pauses_after_death_and_falls_back_to_key_for_non_smtc_app() {
        // Returning manually while still dead in round-over must pause the browser once.
        // 死后切到浏览器、在回合结束仍死亡时手动切回，应暂停浏览器一次。
        let (mut e, mut m, mut cfg) = (Engine::default(), mock(), window_cfg());
        cfg.auto_switch_out = false;
        cfg.window.as_mut().unwrap().path = "msedge.exe".into();
        cfg.action = Action::Pause;
        m.direct_media = true;
        e.on_snapshot(&snap(100, false, "live", "live"), &cfg, &mut m);
        e.on_snapshot(&snap(0, false, "live", "live"), &cfg, &mut m);
        m.away = true;
        e.on_snapshot(&snap(0, false, "live", "live"), &cfg, &mut m);
        m.away = false;
        e.on_snapshot(&snap(0, false, "over", "live"), &cfg, &mut m);
        e.on_snapshot(&snap(100, false, "freezetime", "live"), &cfg, &mut m);
        assert_eq!(m.log.iter().filter(|s| *s == "direct_pause").count(), 1);

        // Non-SMTC app falls back to the media key only while playing sound.
        // 不支持直接控制的程序仅在发声时回退到媒体键。
        let (mut e2, mut m2) = (Engine::default(), mock());
        let cfg2 = Config { auto_switch_out: false, action: Action::Pause, ..window_cfg() };
        m2.audio_playing = true;
        e2.on_snapshot(&snap(100, false, "live", "live"), &cfg2, &mut m2);
        m2.away = true;
        e2.on_snapshot(&snap(100, false, "freezetime", "live"), &cfg2, &mut m2);
        assert_eq!(keys(&m2), 1);
    }

    #[test]
    fn non_exe_app_shortcut_does_not_minimize_browsers_or_press_media_key() {
        for resolved in ["", "spotify.lnk"] {
            let (mut e, mut m) = (Engine::default(), mock());
            m.app_exe_override = Some(resolved.into());
            let cfg = Config { target_type: TargetType::App, app: "spotify.lnk".into(), action: Action::Pause, ..Config::default() };
            e.on_snapshot(&snap(0, false, "live", "live"), &cfg, &mut m);
            e.on_switch_out_timer(&cfg, &mut m);
            media_checks(&mut e, &cfg, &mut m);
            e.on_snapshot(&snap(100, false, "freezetime", "live"), &cfg, &mut m);
            assert!(!has(&m, "minimize_all_browsers") && keys(&m) == 0);
        }
    }

    #[test]
    fn url_close_terminates_custom_default_browser() {
        let (mut e, mut m) = (Engine::default(), mock());
        m.browser = "vivaldi.exe".into();
        let cfg = Config { target_type: TargetType::Url, url: "example.com".into(), action: Action::Close, ..Config::default() };
        e.on_snapshot(&snap(0, false, "live", "live"), &cfg, &mut m);
        e.on_switch_out_timer(&cfg, &mut m);
        e.on_snapshot(&snap(100, false, "freezetime", "live"), &cfg, &mut m);
        assert!(has(&m, "kill vivaldi.exe") && has(&m, "kill_browsers"));
    }

    #[test]
    fn stale_restore_timer_does_not_restore_after_new_death() {
        let (mut e, mut m, cfg) = (Engine::default(), mock(), window_cfg());
        e.on_snapshot(&snap(0, false, "live", "live"), &cfg, &mut m);
        e.on_switch_out_timer(&cfg, &mut m);
        e.on_snapshot(&snap(100, false, "live", "live"), &cfg, &mut m);
        m.log.clear();
        e.on_snapshot(&snap(0, false, "live", "live"), &cfg, &mut m);
        e.on_restore_timer(&mut m);
        assert!(!has(&m, "restore_game_now"));
    }

    #[test]
    fn config_change_restores_immediately_on_disable_and_cancels_return_countdown() {
        let (mut e, mut m, mut cfg) = (Engine::default(), mock(), window_cfg());
        e.on_snapshot(&snap(0, false, "live", "live"), &cfg, &mut m);
        e.on_switch_out_timer(&cfg, &mut m);
        cfg.enabled = false;
        e.on_config_changed(&cfg, &mut m);
        assert!(has(&m, "restore_game"));

        let mut cfg2 = Config { auto_switch_out: false, return_delay: 5, ..window_cfg() };
        let (mut e2, mut m2) = (Engine::default(), mock());
        m2.away = true;
        e2.on_snapshot(&snap(100, false, "live", "live"), &cfg2, &mut m2);
        e2.on_snapshot(&snap(100, false, "freezetime", "live"), &cfg2, &mut m2);
        cfg2.enabled = false;
        e2.on_config_changed(&cfg2, &mut m2);
        e2.on_return_timer(&cfg2, &mut m2);
        assert_eq!(m2.log, ["return_in 5000", "stop_return"]);
    }

    #[test]
    fn manual_switch_in_default_mode_survives_empty_gsi_update() {
        let (mut e, mut m, cfg) = (Engine::default(), mock(), window_cfg());
        e.on_snapshot(&snap(100, false, "live", "live"), &cfg, &mut m);
        m.away = true;
        e.on_snapshot(&snap(100, false, "over", "live"), &cfg, &mut m);
        e.on_snapshot(&Snapshot::default(), &cfg, &mut m);
        e.on_snapshot(&snap(100, false, "freezetime", "live"), &cfg, &mut m);
        assert_eq!(m.log, ["restore_game_now"]);
    }

    #[test]
    fn turning_off_pause_action_clears_pending_browser_pause_recheck() {
        let (mut e, mut m, mut cfg) = (Engine::default(), mock(), window_cfg());
        cfg.window.as_mut().unwrap().path = "msedge.exe".into();
        cfg.action = Action::Pause;
        m.direct_media = true;
        e.on_snapshot(&snap(100, false, "live", "live"), &cfg, &mut m);
        m.away = true;
        e.on_snapshot(&snap(100, false, "freezetime", "live"), &cfg, &mut m);
        assert_eq!(m.log.iter().filter(|s| *s == "direct_pause").count(), 1);
        m.away = false;
        cfg.action = Action::None;
        e.on_media_check_timer(&cfg, &mut m);
        assert_eq!(m.log.iter().filter(|s| *s == "direct_pause").count(), 1);
    }

    #[test]
    fn manual_switch_during_halftime_returns_on_second_half_buy_phase() {
        let (mut e, mut m, cfg) = (Engine::default(), mock(), window_cfg());
        e.on_snapshot(&snap(100, false, "freezetime", "intermission"), &cfg, &mut m);
        m.away = true;
        e.on_snapshot(&snap(100, false, "freezetime", "intermission"), &cfg, &mut m);
        assert!(m.log.is_empty());
        e.on_snapshot(&snap(100, false, "freezetime", "live"), &cfg, &mut m);
        assert_eq!(m.log, ["restore_game_now"]);
    }

    #[test]
    fn live_fallback_returns_again_after_manual_switch_out_during_timeout() {
        let (mut e, mut m) = (Engine::default(), mock());
        m.direct_media = true;
        let cfg = Config { action: Action::Pause, ..window_cfg() };
        e.on_snapshot(&snap(0, false, "live", "live"), &cfg, &mut m);
        e.on_switch_out_timer(&cfg, &mut m);
        e.on_snapshot(&snap(100, false, "freezetime", "live"), &cfg, &mut m);
        e.on_restore_timer(&mut m);
        assert!(has(&m, "restore_game_now"));
        m.log.clear();

        // Player sees a timeout during buy time and manually switches back out.
        // 玩家在买枪阶段看到暂停，又手动切出去看视频。
        m.away = true;
        e.on_snapshot(&snap(100, false, "freezetime", "live"), &cfg, &mut m);
        assert!(m.log.is_empty());

        // Timeout ends and round goes live: immediately pull player back and pause media.
        // 暂停结束进入 live：立即拉回游戏并暂停媒体。
        e.on_snapshot(&snap(100, false, "live", "live"), &cfg, &mut m);
        assert_eq!(m.log, ["restore_game_now", "direct_pause"]);

        // Switching out again mid-round must not keep yanking focus on every live tick.
        // 回合进行途中再次切出，不应在后续每条 live 消息上反复抢焦点。
        m.log.clear();
        e.on_snapshot(&snap(100, false, "live", "live"), &cfg, &mut m);
        assert!(m.log.is_empty());
    }

    #[test]
    fn live_fallback_skips_remaining_return_delay_when_round_goes_live() {
        // Auto-switch-out mode: pending return timer is bypassed as soon as round goes live.
        let (mut e, mut m) = (Engine::default(), mock());
        let cfg = Config { return_delay: 8, ..window_cfg() };
        e.on_snapshot(&snap(0, false, "live", "live"), &cfg, &mut m);
        e.on_switch_out_timer(&cfg, &mut m);
        m.log.clear();
        e.on_snapshot(&snap(100, false, "freezetime", "live"), &cfg, &mut m);
        assert_eq!(m.log, ["return_in 8000"]);
        e.on_snapshot(&snap(100, false, "live", "live"), &cfg, &mut m);
        assert_eq!(m.log, ["return_in 8000", "stop_return", "restore_game"]);

        // Return-only mode: pending manual return timer is bypassed immediately on live.
        let (mut e2, mut m2) = (Engine::default(), mock());
        m2.away = true;
        let cfg2 = Config { auto_switch_out: false, return_delay: 8, ..window_cfg() };
        e2.on_snapshot(&snap(100, false, "over", "live"), &cfg2, &mut m2);
        e2.on_snapshot(&snap(100, false, "freezetime", "live"), &cfg2, &mut m2);
        assert_eq!(m2.log, ["return_in 8000"]);
        e2.on_snapshot(&snap(100, false, "live", "live"), &cfg2, &mut m2);
        assert_eq!(m2.log, ["return_in 8000", "stop_return", "restore_game_now"]);
    }

    #[test]
    fn live_fallback_does_not_steal_focus_from_background_only_game() {
        let (mut e, mut m, cfg) = (Engine::default(), mock(), window_cfg());
        m.away = true;
        e.on_snapshot(&snap(100, false, "freezetime", "live"), &cfg, &mut m);
        e.on_snapshot(&snap(100, false, "live", "live"), &cfg, &mut m);
        assert!(m.log.is_empty());
    }

    #[test]
    fn live_fallback_catches_immediate_switch_out_after_delayed_buy_return() {
        let (mut e, mut m) = (Engine::default(), mock());
        let cfg = Config { return_delay: 5, ..window_cfg() };
        e.on_snapshot(&snap(0, false, "live", "live"), &cfg, &mut m);
        e.on_switch_out_timer(&cfg, &mut m);
        e.on_snapshot(&snap(100, false, "freezetime", "live"), &cfg, &mut m);
        e.on_snapshot(&snap(100, false, "freezetime", "live"), &cfg, &mut m);
        e.on_return_timer(&cfg, &mut m);
        e.on_restore_timer(&mut m);
        m.log.clear();

        // Player switches out right before freezetime ends, with no extra freezetime snapshot.
        m.away = true;
        e.on_snapshot(&Snapshot::default(), &cfg, &mut m);
        e.on_snapshot(&snap(100, false, "live", "live"), &cfg, &mut m);
        assert_eq!(m.log, ["restore_game_now"]);
    }
}
