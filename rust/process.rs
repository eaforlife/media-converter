use crate::config::Result;
use std::{
    ffi::OsStr,
    io::Read,
    process::{Command, Output, Stdio},
    thread,
    time::{Duration, Instant},
};

pub fn command(program: impl AsRef<OsStr>) -> Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let mut command = Command::new(program);
        command.creation_flags(0x08000000);
        command
    }
    #[cfg(not(windows))]
    {
        Command::new(program)
    }
}

pub fn capture(command: &mut Command, timeout: Duration) -> Result<Output> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();
    let stdout = thread::spawn(move || read_pipe(stdout));
    let stderr = thread::spawn(move || read_pipe(stderr));
    let started = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if started.elapsed() >= timeout {
            let _ = child.kill();
            let _ = child.wait();
            let _ = stdout.join();
            let _ = stderr.join();
            return Err(format!("{} timed out", command.get_program().to_string_lossy()).into());
        }
        thread::sleep(Duration::from_millis(15));
    };
    Ok(Output {
        status,
        stdout: stdout.join().map_err(|_| "stdout reader failed")??,
        stderr: stderr.join().map_err(|_| "stderr reader failed")??,
    })
}

fn read_pipe(mut pipe: impl Read) -> std::io::Result<Vec<u8>> {
    let mut output = Vec::new();
    (&mut pipe)
        .take(16 * 1024 * 1024)
        .read_to_end(&mut output)?;
    std::io::copy(&mut pipe, &mut std::io::sink())?;
    Ok(output)
}
