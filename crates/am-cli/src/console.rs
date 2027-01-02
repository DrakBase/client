//! Ce que l'outil dit pendant qu'il travaille : ses lignes, ses avertissements et la progression
//! d'un envoi. La commande `drakbase` les écrit au terminal. L'app de bureau (`desktop/`), qui
//! appelle les mêmes fonctions, les reçoit à la place : [`listen`] détourne tout ce que dit un fil
//! d'exécution, et ce fil seulement.
//!
//! [`say!`] remplace `println!`, et [`alert!`] `eprintln!`.

use std::cell::RefCell;
use std::fmt;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::process::CommandExt;
use std::process::{Command, ExitStatus, Stdio};
use std::rc::Rc;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::Duration;

/// Intervalle entre deux regards sur une demande d'arrêt, quand le programme lancé se tait.
const CANCEL_POLL: Duration = Duration::from_millis(200);

/// Ce qui reçoit les paroles de l'outil, à la place du terminal.
pub trait Listener {
    /// Une ligne ordinaire.
    fn line(&self, text: &str);
    /// Un avertissement, que la commande écrit sur la sortie d'erreur.
    fn alert(&self, text: &str);
    /// Un envoi en cours : son nom, les octets partis et le total.
    fn progress(&self, label: &str, sent: u64, total: u64);
    /// Vrai si l'utilisateur a demandé d'arrêter : le programme lancé par [`run`] l'est alors.
    fn cancelled(&self) -> bool {
        false
    }
}

thread_local! {
    static LISTENER: RefCell<Option<Rc<dyn Listener>>> = const { RefCell::new(None) };
}

/// Lance `work` en donnant à `listener` tout ce que l'outil dit sur ce fil.
pub fn listen<T>(listener: Rc<dyn Listener>, work: impl FnOnce() -> T) -> T {
    /// Rend la place à l'auditeur précédent, même si `work` panique.
    struct Restore(Option<Rc<dyn Listener>>);
    impl Drop for Restore {
        fn drop(&mut self) {
            LISTENER.with(|current| current.replace(self.0.take()));
        }
    }
    let _restore = Restore(LISTENER.with(|current| current.replace(Some(listener))));
    work()
}

/// L'auditeur de ce fil, s'il y en a un : pour lui répéter ce qu'un autre, posé par-dessus, a retenu.
pub fn listener() -> Option<Rc<dyn Listener>> {
    LISTENER.with(|current| current.borrow().clone())
}

/// Vrai si l'utilisateur a demandé d'arrêter le travail de ce fil : pour une attente qui ne lance rien.
pub fn cancelled() -> bool {
    listener().is_some_and(|listener| listener.cancelled())
}

/// Une ligne ordinaire ; voir [`say!`].
pub fn line(text: fmt::Arguments<'_>) {
    match listener() {
        Some(listener) => listener.line(&text.to_string()),
        None => println!("{text}"),
    }
}

/// Un avertissement ; voir [`alert!`].
pub fn warn(text: fmt::Arguments<'_>) {
    match listener() {
        Some(listener) => listener.alert(&text.to_string()),
        None => eprintln!("{text}"),
    }
}

/// Une ligne ordinaire, comme `println!`.
macro_rules! say {
    () => { $crate::console::line(format_args!("")) };
    ($($text:tt)*) => { $crate::console::line(format_args!($($text)*)) };
}

/// Un avertissement, comme `eprintln!`.
macro_rules! alert {
    ($($text:tt)*) => { $crate::console::warn(format_args!($($text)*)) };
}

/// Lance un programme dont la sortie se lit au fil de l'eau, `input` sur son entrée standard. Au
/// terminal, il y écrit lui-même ; sinon chacune de ses lignes va à l'auditeur.
pub fn run(command: &mut Command, input: Option<&[u8]>) -> io::Result<ExitStatus> {
    if input.is_some() {
        command.stdin(Stdio::piped());
    }
    let listener = listener();
    if listener.is_some() {
        // Son propre groupe : l'arrêter arrête aussi ce qu'il a lancé (npx, cargo, rustc…).
        command
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0);
    }
    let mut child = command.spawn()?;
    if let (Some(input), Some(mut stdin)) = (input, child.stdin.take()) {
        stdin.write_all(input)?;
    }
    if let Some(listener) = listener {
        // L'auditeur ne change pas de fil : deux lecteurs lui passent les lignes, dans l'ordre où
        // elles arrivent. Le canal se ferme quand les deux sorties sont finies.
        let (sender, lines) = mpsc::channel();
        if let Some(stdout) = child.stdout.take() {
            forward(stdout, sender.clone());
        }
        if let Some(stderr) = child.stderr.take() {
            forward(stderr, sender.clone());
        }
        drop(sender);
        let mut stopped = false;
        loop {
            match lines.recv_timeout(CANCEL_POLL) {
                Ok(line) => listener.line(&line),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
            if !stopped && listener.cancelled() {
                stopped = true;
                let group = format!("-{}", child.id());
                Command::new("/bin/kill")
                    .args(["-TERM", "--", &group])
                    .status()?;
            }
        }
    }
    child.wait()
}

fn forward(source: impl Read + Send + 'static, lines: mpsc::Sender<String>) {
    thread::spawn(move || {
        let mut source = BufReader::new(source);
        let mut bytes = Vec::new();
        // Une sortie qui n'est pas en UTF-8 ne doit pas arrêter la lecture : le programme se
        // bloquerait sur un tube plein.
        while matches!(source.read_until(b'\n', &mut bytes), Ok(read) if read > 0) {
            let line = String::from_utf8_lossy(&bytes).trim_end().to_owned();
            bytes.clear();
            if lines.send(line).is_err() {
                return;
            }
        }
    });
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Garde tout ce qu'il entend.
    #[derive(Default)]
    pub(crate) struct Heard(pub(crate) RefCell<Vec<String>>);

    impl Listener for Heard {
        fn line(&self, text: &str) {
            self.0.borrow_mut().push(text.to_owned());
        }

        fn alert(&self, text: &str) {
            self.0.borrow_mut().push(format!("! {text}"));
        }

        fn progress(&self, label: &str, sent: u64, total: u64) {
            self.0.borrow_mut().push(format!("{label} {sent}/{total}"));
        }
    }

    #[test]
    fn a_listener_hears_its_thread_until_the_work_ends() {
        let heard = Rc::new(Heard::default());
        let result = listen(heard.clone(), || {
            say!("une ligne, {}", 1);
            alert!("un avertissement");
            say!();
            // Un autre fil garde le terminal.
            thread::spawn(|| assert!(listener().is_none()))
                .join()
                .unwrap();
            42
        });
        assert_eq!(result, 42);
        assert_eq!(
            *heard.0.borrow(),
            ["une ligne, 1", "! un avertissement", ""]
        );
        assert!(listener().is_none());
    }

    #[test]
    fn a_cancelled_program_stops_with_what_it_started() {
        struct Impatient;
        impl Listener for Impatient {
            fn line(&self, _: &str) {}
            fn alert(&self, _: &str) {}
            fn progress(&self, _: &str, _: u64, _: u64) {}
            fn cancelled(&self) -> bool {
                true
            }
        }
        let started = std::time::Instant::now();
        let status = listen(Rc::new(Impatient), || {
            run(
                Command::new("/bin/sh").args(["-c", "sleep 60 & wait"]),
                None,
            )
        })
        .unwrap();
        assert!(!status.success());
        assert!(started.elapsed() < Duration::from_secs(20));
    }

    #[test]
    fn a_program_is_heard_line_by_line() {
        let heard = Rc::new(Heard::default());
        let status = listen(heard.clone(), || {
            run(
                Command::new("/bin/sh").args(["-c", "cat; printf 'fin\\351\\n'; exit 3"]),
                Some(b"premi\xc3\xa8re\nseconde\n"),
            )
        })
        .unwrap();
        assert_eq!(status.code(), Some(3));
        assert_eq!(*heard.0.borrow(), ["première", "seconde", "fin\u{fffd}"]);
    }
}
