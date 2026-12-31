//! Une question posée à un programme : sa version, s'il tourne, ce qu'il sait. Un programme figé accepte
//! la question et n'y répond jamais : aucune ne s'attend sans limite.

use std::io;
use std::process::{Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

/// Ce qu'on attend d'une question simple.
pub const PATIENCE: Duration = Duration::from_secs(10);

/// La réponse de `command`, ou `None` s'il n'a pas fini à temps : il est alors arrêté. Pour une réponse
/// de quelques lignes : elle n'est lue qu'à la fin, et une longue sortie bloquerait le programme.
pub fn ask(command: &mut Command, patience: Duration) -> io::Result<Option<Output>> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let deadline = Instant::now() + patience;
    while child.try_wait()?.is_none() {
        if Instant::now() >= deadline {
            child.kill()?;
            child.wait()?;
            return Ok(None);
        }
        thread::sleep(Duration::from_millis(20));
    }
    child.wait_with_output().map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_frozen_program_is_stopped_and_an_answer_is_read() {
        let mut shell = Command::new("/bin/sh");
        let asked = Instant::now();
        let silent = ask(
            shell.args(["-c", "exec sleep 60"]),
            Duration::from_millis(300),
        );
        assert!(silent.unwrap().is_none());
        assert!(asked.elapsed() < Duration::from_secs(10));

        let mut shell = Command::new("/bin/sh");
        let answer = ask(shell.args(["-c", "echo 1.2.3; exit 4"]), PATIENCE);
        let answer = answer.unwrap().unwrap();
        assert_eq!(answer.stdout, b"1.2.3\n");
        assert_eq!(answer.status.code(), Some(4));
        assert!(ask(&mut Command::new("/nulle/part"), PATIENCE).is_err());
    }
}
