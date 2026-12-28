//! Keep the lifetime of the Windows TUI tied to the console that opened it.
use std::{
    future::Future,
    io::{self, IsTerminal},
    os::windows::io::AsRawHandle,
    process::ExitCode,
    time::Duration,
};

use anyhow::Result;
use tokio::{runtime::Builder, signal::windows, time::sleep};
use windows_sys::Win32::{
    Foundation::HANDLE,
    System::Console::{
        ENABLE_EXTENDED_FLAGS, ENABLE_MOUSE_INPUT, ENABLE_QUICK_EDIT_MODE,
        ENABLE_VIRTUAL_TERMINAL_INPUT, GetConsoleMode, GetConsoleProcessList, SetConsoleMode,
    },
};

pub fn start(client: impl Future<Output = Result<ExitCode>>) -> Result<ExitCode> {
    let runtime = Builder::new_current_thread().enable_all().build()?;
    let result = runtime.block_on(client);
    // A cancelled connection may still have an OS DNS lookup running in the
    // blocking pool. Do not keep the console process alive waiting for it.
    runtime.shutdown_timeout(Duration::from_secs(1));
    if let Err(error) = &result
        && std::env::args_os().nth(1).is_none()
        && io::stdin().is_terminal()
        && io::stdout().is_terminal()
        && io::stderr().is_terminal()
        && private_console()
    {
        eprintln!("Redis TUI {}: {error:#}", env!("CARGO_PKG_VERSION"));
        eprintln!("Closing in 8 seconds. Run Start-Redis-TUI.cmd for diagnostics.");
        std::thread::sleep(Duration::from_secs(8));
        return Ok(ExitCode::FAILURE);
    }
    result
}

fn private_console() -> bool {
    let mut pid = 0;
    // SAFETY: the buffer has room for one PID. A larger return value means
    // there are other processes attached (for example, the invoking shell).
    unsafe { GetConsoleProcessList(&mut pid, 1) == 1 && pid == std::process::id() }
}

struct Mode {
    handle: HANDLE,
    flags: u32,
}

impl Mode {
    fn save(handle: HANDLE) -> io::Result<Self> {
        let mut flags = 0;
        // SAFETY: we borrow the standard handle and supply writable storage.
        if unsafe { GetConsoleMode(handle, &mut flags) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { handle, flags })
    }

    fn set(&self, flags: u32) -> io::Result<()> {
        // SAFETY: standard handles remain owned by the process, not this guard.
        if unsafe { SetConsoleMode(self.handle, flags) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

impl Drop for Mode {
    fn drop(&mut self) {
        let _ = self.set(self.flags);
    }
}

pub struct ConsoleModes {
    _input: Mode,
    _output: Mode,
}

impl ConsoleModes {
    pub fn enter() -> io::Result<Self> {
        let input = Mode::save(io::stdin().as_raw_handle())?;
        let output = Mode::save(io::stdout().as_raw_handle())?;
        // Classic conhost can suspend a program indefinitely on a mouse
        // selection. Crossterm reads native key records, not mouse or VT input.
        input.set(
            (input.flags | ENABLE_EXTENDED_FLAGS)
                & !(ENABLE_QUICK_EDIT_MODE | ENABLE_MOUSE_INPUT | ENABLE_VIRTUAL_TERMINAL_INPUT),
        )?;
        Ok(Self {
            _input: input,
            _output: output,
        })
    }
}

pub async fn until_closed(session: impl Future<Output = Result<()>>) -> Result<()> {
    let mut close = windows::ctrl_close()?;
    let mut interrupt = windows::ctrl_c()?;
    let mut cancel = windows::ctrl_break()?;
    tokio::select! {
        result = session => result,
        _ = close.recv() => Ok(()),
        _ = interrupt.recv() => Ok(()),
        _ = cancel.recv() => Ok(()),
        // A detached console can disappear without delivering CTRL_CLOSE_EVENT.
        // Crossterm's background event reader retries input errors indefinitely.
        () = async {
            while io::stdin().is_terminal() && io::stdout().is_terminal() {
                sleep(Duration::from_millis(500)).await;
            }
        } => Ok(()),
    }
}
