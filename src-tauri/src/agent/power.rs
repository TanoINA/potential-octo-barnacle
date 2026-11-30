use std::sync::{Mutex, OnceLock};

#[derive(Default)]
struct PowerState {
    count: usize,
    #[cfg(unix)]
    inhibit_child: Option<std::process::Child>,
}

static POWER_STATE: OnceLock<Mutex<PowerState>> = OnceLock::new();

#[cfg(windows)]
fn set_windows_keep_awake(enable: bool) {
    use std::sync::mpsc;

    static TX: OnceLock<mpsc::Sender<bool>> = OnceLock::new();
    let tx = TX.get_or_init(|| {
        let (sender, receiver) = mpsc::channel::<bool>();
        std::thread::Builder::new()
            .name("aether-keep-awake".into())
            .spawn(move || {
                #[link(name = "kernel32")]
                extern "system" {
                    fn SetThreadExecutionState(es_flags: u32) -> u32;
                }
                const ES_CONTINUOUS: u32 = 0x8000_0000;
                const ES_SYSTEM_REQUIRED: u32 = 0x0000_0001;
                while let Ok(active) = receiver.recv() {
                    // Selalu jalankan di thread OS yang sama karena SetThreadExecutionState bersifat per-thread.
                    let flags = if active {
                        ES_CONTINUOUS | ES_SYSTEM_REQUIRED
                    } else {
                        ES_CONTINUOUS
                    };
                    unsafe {
                        SetThreadExecutionState(flags);
                    }
                }
            })
            .ok();
        sender
    });
    let _ = tx.send(enable);
}

fn state_lock() -> &'static Mutex<PowerState> {
    POWER_STATE.get_or_init(Default::default)
}

#[derive(Debug)]
pub struct KeepAwakeGuard {
    _private: (),
}

impl KeepAwakeGuard {
    pub fn acquire() -> Self {
        if let Ok(mut state) = state_lock().lock() {
            let was_zero = state.count == 0;
            state.count += 1;
            if was_zero {
                #[cfg(windows)]
                set_windows_keep_awake(true);
                #[cfg(target_os = "macos")]
                {
                    let mut cmd = std::process::Command::new("caffeinate");
                    cmd.arg("-i")
                        .stdin(std::process::Stdio::null())
                        .stdout(std::process::Stdio::null())
                        .stderr(std::process::Stdio::null());
                    if let Ok(child) = cmd.spawn() {
                        state.inhibit_child = Some(child);
                    }
                }
                #[cfg(all(unix, not(target_os = "macos")))]
                {
                    use std::os::unix::process::CommandExt;
                    let mut cmd = std::process::Command::new("systemd-inhibit");
                    cmd.args([
                        "--what=idle",
                        "--who=AetherAgent",
                        "--why=Agent task running",
                        "sleep",
                        "infinity",
                    ])
                    .process_group(0)
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null());
                    if let Ok(child) = cmd.spawn() {
                        state.inhibit_child = Some(child);
                    }
                }
            }
        }
        Self { _private: () }
    }
}

impl Drop for KeepAwakeGuard {
    fn drop(&mut self) {
        if let Ok(mut state) = state_lock().lock() {
            state.count = state.count.saturating_sub(1);
            if state.count == 0 {
                #[cfg(windows)]
                set_windows_keep_awake(false);
                #[cfg(unix)]
                if let Some(mut child) = state.inhibit_child.take() {
                    #[cfg(not(target_os = "macos"))]
                    {
                        let pid = child.id() as libc::pid_t;
                        if pid > 0 {
                            unsafe {
                                libc::kill(-pid, libc::SIGKILL);
                            }
                        }
                    }
                    let _ = child.kill();
                    let _ = child.wait();
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keep_awake_guard_refcounts_cleanly() {
        let baseline = state_lock().lock().unwrap().count;
        let g1 = KeepAwakeGuard::acquire();
        assert!(state_lock().lock().unwrap().count >= baseline + 1);
        let g2 = KeepAwakeGuard::acquire();
        assert!(state_lock().lock().unwrap().count >= baseline + 2);
        drop(g2);
        assert!(state_lock().lock().unwrap().count >= baseline + 1);
        drop(g1);
        assert!(state_lock().lock().unwrap().count <= baseline + 1);
    }
}
