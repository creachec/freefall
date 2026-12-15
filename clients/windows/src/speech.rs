//! Local speech through SAPI. Even an asynchronous Speak can take time to
//! open a device. One worker owns COM and calls SAPI off the session thread.

use freefall_client_core::backend::Speech;

#[cfg(not(windows))]
pub fn system() -> Option<Box<dyn Speech>> {
    None
}

#[cfg(windows)]
pub fn system() -> Option<Box<dyn Speech>> {
    worker::start(sapi::open)
}

#[cfg(any(windows, test))]
mod worker {
    use super::Speech;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::mpsc::{Receiver, Sender, TryRecvError, channel};
    use std::thread;
    use std::time::Duration;

    enum Command {
        Say(u64, String, Sender<()>),
        Quit,
    }

    struct Worker {
        tx: Sender<Command>,
        thread: thread::Thread,
        generation: Arc<AtomicU64>,
        pending: Option<Receiver<()>>,
        done: Receiver<()>,
    }

    pub fn start(
        open: impl FnOnce() -> Option<Box<dyn Speech>> + Send + 'static,
    ) -> Option<Box<dyn Speech>> {
        let (ready, init) = channel();
        let (exited, done) = channel();
        let generation = Arc::new(AtomicU64::new(0));
        let current = generation.clone();
        let worker = thread::Builder::new()
            .name("freefall-speech".into())
            .spawn(move || {
                let Some(voice) = open() else { return };
                let (tx, rx) = channel();
                if ready.send(tx).is_err() {
                    return;
                }
                play(voice, rx, &current);
                let _ = exited.send(());
            })
            .ok()?;
        // Initialization happens before the session starts. A missing voice
        // drops the sender, leaving the client in text-only mode.
        Some(Box::new(Worker {
            tx: init.recv_timeout(Duration::from_secs(3)).ok()?,
            thread: worker.thread().clone(),
            generation,
            pending: None,
            done,
        }))
    }

    fn play(mut voice: Box<dyn Speech>, rx: Receiver<Command>, current: &AtomicU64) {
        // Send one line at a time so changing voices cannot affect a line
        // already playing. A stop invalidates the rest of that generation.
        while let Ok(Command::Say(id, text, pending)) = rx.recv() {
            if current.load(Ordering::Relaxed) != id || voice.speak(&text).is_err() {
                continue;
            }
            loop {
                if current.load(Ordering::Relaxed) != id {
                    voice.stop();
                    break;
                }
                if !voice.speaking() {
                    break;
                }
                // Cancellation wakes the worker immediately.
                thread::park_timeout(Duration::from_millis(10));
            }
            // The latest receiver stays connected through all earlier lines.
            drop(pending);
        }
    }

    impl Speech for Worker {
        fn speak(&mut self, text: &str) -> Result<(), String> {
            let id = self.generation.load(Ordering::Relaxed);
            let (pending, finished) = channel();
            self.tx
                .send(Command::Say(id, text.into(), pending))
                .map_err(|_| "speech worker stopped".to_string())?;
            self.pending = Some(finished);
            Ok(())
        }

        fn stop(&mut self) {
            self.generation.fetch_add(1, Ordering::Relaxed);
            self.thread.unpark();
        }

        fn speaking(&self) -> bool {
            self.pending
                .as_ref()
                .is_some_and(|finished| matches!(finished.try_recv(), Err(TryRecvError::Empty)))
        }
    }

    impl Drop for Worker {
        fn drop(&mut self) {
            self.stop();
            let _ = self.tx.send(Command::Quit);
            // A stalled audio driver must not hang client shutdown.
            let _ = self.done.recv_timeout(Duration::from_secs(1));
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        struct Voice {
            events: Sender<String>,
            resume: Receiver<()>,
        }

        impl Speech for Voice {
            fn speak(&mut self, text: &str) -> Result<(), String> {
                self.events.send(text.into()).unwrap();
                if text == "playing" {
                    self.resume.recv_timeout(Duration::from_secs(2)).unwrap();
                }
                if text == "failed" {
                    return Err("device error".into());
                }
                Ok(())
            }

            fn stop(&mut self) {
                self.events.send("stop".into()).unwrap();
            }

            fn speaking(&self) -> bool {
                self.resume.try_recv().is_err()
            }
        }

        #[test]
        fn failed_initialization_leaves_the_client_silent() {
            assert!(start(|| None).is_none());
        }

        #[test]
        fn stop_skips_stale_lines_even_while_the_device_is_opening() {
            let (events, seen) = channel();
            let (go, resume) = channel();
            let mut voice = start(move || Some(Box::new(Voice { events, resume }))).unwrap();
            voice.speak("playing").unwrap();
            assert_eq!(
                seen.recv_timeout(Duration::from_secs(2)).unwrap(),
                "playing"
            );
            voice.speak("queued").unwrap();
            assert!(voice.speaking());
            voice.stop();
            voice.speak("new").unwrap();
            go.send(()).unwrap();
            assert_eq!(seen.recv_timeout(Duration::from_secs(2)).unwrap(), "stop");
            assert_eq!(seen.recv_timeout(Duration::from_secs(2)).unwrap(), "new");
            drop(voice);
            assert_eq!(seen.recv_timeout(Duration::from_secs(2)).unwrap(), "stop");
        }

        #[test]
        fn failed_line_does_not_mark_an_earlier_reply_complete() {
            let (events, seen) = channel();
            let (go, resume) = channel();
            let mut voice = start(move || Some(Box::new(Voice { events, resume }))).unwrap();
            voice.speak("first").unwrap();
            voice.speak("failed").unwrap();
            assert_eq!(seen.recv_timeout(Duration::from_secs(2)).unwrap(), "first");
            assert!(voice.speaking());
            assert!(seen.try_recv().is_err());
            go.send(()).unwrap();
            assert_eq!(seen.recv_timeout(Duration::from_secs(2)).unwrap(), "failed");
            voice.speak("recovered").unwrap();
            assert_eq!(
                seen.recv_timeout(Duration::from_secs(2)).unwrap(),
                "recovered"
            );
            voice.stop();
            assert_eq!(seen.recv_timeout(Duration::from_secs(2)).unwrap(), "stop");
        }
    }
}

#[cfg(windows)]
mod sapi {
    use super::Speech;
    use windows::Win32::Foundation::WAIT_TIMEOUT;
    use windows::Win32::Media::Speech::{
        ISpObjectToken, ISpVoice, SPF_ASYNC, SPF_IS_NOT_XML, SPF_PURGEBEFORESPEAK, SpVoice,
    };
    use windows::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
        CoUninitialize,
    };
    use windows::Win32::System::Threading::WaitForSingleObject;
    use windows::core::{BOOL, PCWSTR, w};

    struct Apartment;

    impl Drop for Apartment {
        fn drop(&mut self) {
            // Balance both S_OK and S_FALSE on the thread that initialized COM.
            unsafe { CoUninitialize() }
        }
    }

    struct Sapi {
        voice: ISpVoice,
        default: ISpObjectToken,
        alternate: Option<(Language, ISpObjectToken)>,
        using_alternate: bool,
        // Fields drop in declaration order. Release the voice before COM.
        _apartment: Apartment,
    }

    pub(super) fn open() -> Option<Box<dyn Speech>> {
        unsafe {
            if CoInitializeEx(None, COINIT_MULTITHREADED).is_err() {
                return None;
            }
            let apartment = Apartment;
            let voice: ISpVoice = CoCreateInstance(&SpVoice, None, CLSCTX_INPROC_SERVER).ok()?;
            let default = voice.GetVoice().ok()?;
            Some(Box::new(Sapi {
                voice,
                alternate: alternate_voice(&default),
                using_alternate: false,
                default,
                _apartment: apartment,
            }))
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Language {
        English,
        Chinese,
    }

    // Only pair en-US and zh-CN when one is the user's default. SAPI language
    // attributes use hexadecimal Windows language identifiers.
    fn alternate_voice(default: &ISpObjectToken) -> Option<(Language, ISpObjectToken)> {
        let en = w!("Language=409");
        let zh = w!("Language=804");
        for (primary, other, language) in [(zh, en, Language::English), (en, zh, Language::Chinese)]
        {
            let mut matches = BOOL::default();
            unsafe {
                default.MatchesAttributes(primary, &mut matches).ok()?;
                if matches.as_bool() {
                    let tokens = default
                        .GetCategory()
                        .ok()?
                        .EnumTokens(other, PCWSTR::null())
                        .ok()?;
                    return Some((language, tokens.Item(0).ok()?));
                }
            }
        }
        None
    }

    // Keep a single voice per reply, including names embedded in Chinese.
    // Unknown scripts and lines without letters keep the default voice.
    fn language(text: &str) -> Option<Language> {
        let mut result = None;
        for c in text.chars() {
            match c {
                '\u{3400}'..='\u{4dbf}' | '\u{4e00}'..='\u{9fff}' => {
                    result = Some(Language::Chinese)
                }
                c if c.is_ascii_alphabetic() && result.is_none() => {
                    result = Some(Language::English)
                }
                c if c.is_alphabetic() && !c.is_ascii() => return None,
                _ => {}
            }
        }
        result
    }

    fn wide(text: &str) -> Vec<u16> {
        // A NUL in a JSON string must not silently truncate the rest of a reply.
        text.encode_utf16()
            .map(|unit| if unit == 0 { 0xfffd } else { unit })
            .chain([0])
            .collect()
    }

    impl Speech for Sapi {
        fn speak(&mut self, text: &str) -> Result<(), String> {
            let line = wide(text);
            // SAPI otherwise auto-detects XML when a reply starts with '<'.
            let flags = (SPF_ASYNC.0 | SPF_IS_NOT_XML.0) as u32;
            let queue = || unsafe { self.voice.Speak(PCWSTR(line.as_ptr()), flags, None) };
            if let Some((other, token)) = &self.alternate
                && language(text) == Some(*other)
            {
                if !self.using_alternate {
                    self.using_alternate = unsafe { self.voice.SetVoice(token) }.is_ok();
                }
                if self.using_alternate && queue().is_ok() {
                    return Ok(());
                }
                // An installed token can be unusable. Retry on the default
                // only when SAPI has not accepted the line.
            }
            if self.using_alternate {
                unsafe { self.voice.SetVoice(&self.default) }
                    .map_err(|_| "SAPI could not restore the default voice".to_string())?;
                self.using_alternate = false;
            }
            queue().map_err(|_| "SAPI could not queue speech".into())
        }

        fn stop(&mut self) {
            let flags = (SPF_ASYNC.0 | SPF_PURGEBEFORESPEAK.0) as u32;
            unsafe {
                let _ = self.voice.Speak(PCWSTR::null(), flags, None);
            }
        }

        fn speaking(&self) -> bool {
            // The completion event is borrowed from the voice. Do not close it.
            unsafe {
                let event = self.voice.SpeakCompleteEvent();
                !event.is_invalid() && WaitForSingleObject(event, 0) == WAIT_TIMEOUT
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn selects_one_voice_per_reply_and_leaves_other_scripts_alone() {
            assert_eq!(
                language("Good morning. The train leaves at nine."),
                Some(Language::English)
            );
            assert_eq!(language("你好，下午三点见。"), Some(Language::Chinese));
            assert_eq!(language("欢迎使用 Freefall！"), Some(Language::Chinese));
            assert_eq!(language("Freefall 你好"), Some(Language::Chinese));
            assert_eq!(language("123 🪂"), None);
            assert_eq!(language("日本語のテスト"), None);
            assert_eq!(language("Résumé"), None);
        }

        #[test]
        fn plain_text_survives_utf16_and_embedded_nuls() {
            let mut line = wide("<voice>你好\0 Freefall 🪂</voice>");
            assert_eq!(line.pop(), Some(0));
            assert_eq!(
                String::from_utf16(&line).unwrap(),
                "<voice>你好� Freefall 🪂</voice>"
            );
        }
    }
}
