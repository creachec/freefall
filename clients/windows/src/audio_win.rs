//! Native Windows audio capture (`WinMic`) and streaming playback (`WinVoiceOut`)
//! using Win32 `winmm` (`waveIn*` / `waveOut*`) at 24 kHz mono 16-bit PCM.
//!
//! Uses `CALLBACK_THREAD` + dedicated worker threads (`GetMessageW` /
//! `PostThreadMessageW`, never calling Win32 APIs inside driver callbacks) so
//! capture, playback, and instant barge-in `flush()` remain deadlock-free with
//! zero extra crates.

use std::collections::VecDeque;
use std::mem::size_of;
use std::ptr::{addr_of, addr_of_mut};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering, fence};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use freefall_client_core::backend::VoiceOut;
use windows::Win32::Foundation::{LPARAM, WPARAM};
use windows::Win32::Media::Audio::{
    CALLBACK_THREAD, HWAVEIN, HWAVEOUT, WAVE_FORMAT_PCM, WAVE_MAPPER, WAVEFORMATEX, WAVEHDR,
    WHDR_DONE, WHDR_PREPARED, waveInAddBuffer, waveInClose, waveInOpen, waveInPrepareHeader,
    waveInReset, waveInStart, waveInUnprepareHeader, waveOutClose, waveOutOpen,
    waveOutPrepareHeader, waveOutReset, waveOutUnprepareHeader, waveOutWrite,
};
use windows::Win32::Media::{MM_WIM_DATA, MMSYSERR_NOERROR};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::WindowsAndMessaging::{
    GetMessageW, MSG, PM_NOREMOVE, PeekMessageW, PostThreadMessageW, WM_APP, WM_QUIT,
};
use windows::core::PSTR;

/// Wire PCM format shared with the Freefall brain (`AudioIn` / `VoiceOut`).
pub const SAMPLE_RATE: u32 = 24_000;
pub const CHANNELS: u16 = 1;
pub const BITS_PER_SAMPLE: u16 = 16;
/// 40 ms @ 24 kHz mono = 960 samples = 1920 bytes.
pub const CHUNK_SAMPLES: usize = 960;
pub const CHUNK_BYTES: usize = CHUNK_SAMPLES * (BITS_PER_SAMPLE as usize / 8);

const NUM_IN_BUFFERS: usize = 6;
const MAX_QUEUED_IN_CHUNKS: usize = 256;
const WM_WAKE: u32 = WM_APP + 1;

/// Compute normalized microphone level in `0.0..=1.0` by mapping RMS dBFS
/// from `[-50 dB, 0 dB]` linearly into `[0.0, 1.0]`.
pub fn rms_level_db(pcm: &[u8]) -> f32 {
    let mut sum_sq = 0.0_f64;
    let mut count = 0_usize;
    for sample in pcm.chunks_exact(2) {
        let s = i16::from_le_bytes([sample[0], sample[1]]);
        let norm = f64::from(s) / 32768.0;
        sum_sq += norm * norm;
        count += 1;
    }
    if count == 0 {
        return 0.0;
    }
    let rms = (sum_sq / count as f64).sqrt();
    if rms <= 1e-6 {
        return 0.0;
    }
    let db = 20.0 * rms.log10();
    ((db + 50.0) / 50.0).clamp(0.0, 1.0) as f32
}

fn pcm_format() -> WAVEFORMATEX {
    let block_align = CHANNELS * (BITS_PER_SAMPLE / 8);
    WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_PCM as u16,
        nChannels: CHANNELS,
        nSamplesPerSec: SAMPLE_RATE,
        nAvgBytesPerSec: SAMPLE_RATE * u32::from(block_align),
        nBlockAlign: block_align,
        wBitsPerSample: BITS_PER_SAMPLE,
        cbSize: 0,
    }
}

// ------------------------------------------------------------------ WinMic

struct RawInSlot {
    buf: *mut [u8; CHUNK_BYTES],
    hdr: *mut WAVEHDR,
    prepared: bool,
}

impl RawInSlot {
    fn new() -> Self {
        let buf = Box::into_raw(Box::new([0u8; CHUNK_BYTES]));
        let hdr = Box::into_raw(Box::new(WAVEHDR {
            lpData: PSTR(buf as *mut u8),
            dwBufferLength: CHUNK_BYTES as u32,
            ..Default::default()
        }));
        RawInSlot { buf, hdr, prepared: false }
    }

    unsafe fn flags(&self) -> u32 {
        unsafe { addr_of!((*self.hdr).dwFlags).read_unaligned() }
    }

    unsafe fn bytes_recorded(&self) -> usize {
        unsafe { addr_of!((*self.hdr).dwBytesRecorded).read_unaligned() as usize }
    }

    unsafe fn reset_for_reuse(&self) {
        unsafe {
            addr_of_mut!((*self.hdr).dwBytesRecorded).write_unaligned(0);
            addr_of_mut!((*self.hdr).dwFlags).write_unaligned(WHDR_PREPARED);
        }
    }

    unsafe fn free(self, hwi: HWAVEIN) {
        if self.prepared {
            unsafe {
                let _ = waveInUnprepareHeader(hwi, self.hdr, size_of::<WAVEHDR>() as u32);
            }
        }
        unsafe {
            drop(Box::from_raw(self.hdr));
            drop(Box::from_raw(self.buf));
        }
    }
}

/// Live 24 kHz mono 16-bit PCM microphone capture via Win32 `waveIn`.
pub struct WinMic {
    chunks: Arc<Mutex<VecDeque<Vec<u8>>>>,
    level_bits: Arc<AtomicU32>,
    stop_flag: Arc<AtomicBool>,
    thread_id: u32,
    thread: Option<JoinHandle<()>>,
}

impl WinMic {
    pub fn start() -> Result<Self, String> {
        let chunks = Arc::new(Mutex::new(VecDeque::new()));
        let level_bits = Arc::new(AtomicU32::new(0.0_f32.to_bits()));
        let stop_flag = Arc::new(AtomicBool::new(false));

        let (ready_tx, ready_rx) = mpsc::channel::<Result<u32, String>>();
        let t_chunks = chunks.clone();
        let t_level = level_bits.clone();
        let t_stop = stop_flag.clone();

        let handle = thread::Builder::new()
            .name("freefall-win-mic".into())
            .spawn(move || {
                mic_worker(t_chunks, t_level, t_stop, ready_tx);
            })
            .map_err(|e| format!("could not spawn Windows mic thread: {e}"))?;

        match ready_rx.recv_timeout(Duration::from_secs(3)) {
            Ok(Ok(thread_id)) => Ok(WinMic {
                chunks,
                level_bits,
                stop_flag,
                thread_id,
                thread: Some(handle),
            }),
            Ok(Err(e)) => {
                stop_flag.store(true, Ordering::Release);
                let _ = handle.join();
                Err(e)
            }
            Err(_) => {
                stop_flag.store(true, Ordering::Release);
                Err("timed out opening Windows microphone".into())
            }
        }
    }

    pub fn drain_chunks(&self) -> Vec<Vec<u8>> {
        let mut guard = self.chunks.lock().unwrap_or_else(PoisonError::into_inner);
        guard.drain(..).collect()
    }

    pub fn level(&self) -> f32 {
        f32::from_bits(self.level_bits.load(Ordering::Relaxed))
    }

    pub fn stop(&mut self) {
        self.stop_flag.store(true, Ordering::Release);
        if self.thread_id != 0 {
            unsafe {
                let _ = PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
            }
            self.thread_id = 0;
        }
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
        self.level_bits.store(0.0_f32.to_bits(), Ordering::Relaxed);
    }
}

impl Drop for WinMic {
    fn drop(&mut self) {
        self.stop();
    }
}

fn mic_worker(
    chunks: Arc<Mutex<VecDeque<Vec<u8>>>>,
    level_bits: Arc<AtomicU32>,
    stop_flag: Arc<AtomicBool>,
    ready_tx: Sender<Result<u32, String>>,
) {
    let mut msg = MSG::default();
    unsafe {
        // Ensure this thread has a Win32 message queue before registering CALLBACK_THREAD.
        let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
    }
    let tid = unsafe { GetCurrentThreadId() };

    let fmt = pcm_format();
    let mut hwi = HWAVEIN::default();
    let open_res = unsafe {
        waveInOpen(
            Some(&mut hwi),
            WAVE_MAPPER,
            &fmt,
            Some(tid as usize),
            None,
            CALLBACK_THREAD,
        )
    };
    if open_res != MMSYSERR_NOERROR {
        let _ = ready_tx.send(Err(format!("waveInOpen failed (code {open_res})")));
        return;
    }

    let mut slots: Vec<RawInSlot> = (0..NUM_IN_BUFFERS).map(|_| RawInSlot::new()).collect();
    for slot in &mut slots {
        let prep = unsafe { waveInPrepareHeader(hwi, slot.hdr, size_of::<WAVEHDR>() as u32) };
        if prep != MMSYSERR_NOERROR {
            unsafe {
                let _ = waveInReset(hwi);
                for s in slots {
                    s.free(hwi);
                }
                let _ = waveInClose(hwi);
            }
            let _ = ready_tx.send(Err(format!("waveInPrepareHeader failed (code {prep})")));
            return;
        }
        slot.prepared = true;
        let add = unsafe { waveInAddBuffer(hwi, slot.hdr, size_of::<WAVEHDR>() as u32) };
        if add != MMSYSERR_NOERROR {
            unsafe {
                let _ = waveInReset(hwi);
                for s in slots {
                    s.free(hwi);
                }
                let _ = waveInClose(hwi);
            }
            let _ = ready_tx.send(Err(format!("waveInAddBuffer failed (code {add})")));
            return;
        }
    }

    let start_res = unsafe { waveInStart(hwi) };
    if start_res != MMSYSERR_NOERROR {
        unsafe {
            let _ = waveInReset(hwi);
            for s in slots {
                s.free(hwi);
            }
            let _ = waveInClose(hwi);
        }
        let _ = ready_tx.send(Err(format!("waveInStart failed (code {start_res})")));
        return;
    }

    let _ = ready_tx.send(Ok(tid));

    let mut smooth = 0.0_f32;
    while !stop_flag.load(Ordering::Acquire) && unsafe { GetMessageW(&mut msg, None, 0, 0) }.0 > 0 {
        if stop_flag.load(Ordering::Acquire) {
            break;
        }
        if msg.message != MM_WIM_DATA {
            continue;
        }
        fence(Ordering::Acquire);
        for slot in &mut slots {
            let flags = unsafe { slot.flags() };
            if (flags & WHDR_DONE) == 0 {
                continue;
            }
            let n = unsafe { slot.bytes_recorded() }.min(CHUNK_BYTES);
            if n > 0 {
                let chunk = unsafe { (&(*slot.buf))[..n].to_vec() };
                let cur = rms_level_db(&chunk);
                smooth = if cur > smooth {
                    smooth * 0.35 + cur * 0.65
                } else {
                    smooth * 0.65 + cur * 0.35
                };
                level_bits.store(smooth.to_bits(), Ordering::Relaxed);
                let mut guard = chunks.lock().unwrap_or_else(PoisonError::into_inner);
                while guard.len() >= MAX_QUEUED_IN_CHUNKS {
                    guard.pop_front();
                }
                guard.push_back(chunk);
            }
            if !stop_flag.load(Ordering::Acquire) {
                unsafe {
                    slot.reset_for_reuse();
                    let _ = waveInAddBuffer(hwi, slot.hdr, size_of::<WAVEHDR>() as u32);
                }
            }
        }
    }

    unsafe {
        let _ = waveInReset(hwi);
        for slot in slots {
            slot.free(hwi);
        }
        let _ = waveInClose(hwi);
    }
}

// ------------------------------------------------------------------ WinVoiceOut

enum OutCmd {
    Play(u64, Vec<u8>),
    Flush(u64),
    Quit,
}

struct OutBlock {
    data_ptr: *mut u8,
    data_len: usize,
    hdr: *mut WAVEHDR,
    prepared: bool,
}

impl OutBlock {
    fn from_pcm(pcm: Vec<u8>) -> Self {
        let boxed = pcm.into_boxed_slice();
        let data_len = boxed.len();
        let data_ptr = Box::into_raw(boxed) as *mut u8;
        let hdr = Box::into_raw(Box::new(WAVEHDR {
            lpData: PSTR(data_ptr),
            dwBufferLength: data_len as u32,
            ..Default::default()
        }));
        OutBlock { data_ptr, data_len, hdr, prepared: false }
    }

    fn is_done(&self) -> bool {
        fence(Ordering::Acquire);
        let flags = unsafe { addr_of!((*self.hdr).dwFlags).read_unaligned() };
        (flags & WHDR_DONE) != 0
    }

    unsafe fn free(self, hwo: HWAVEOUT) {
        if self.prepared {
            unsafe {
                let _ = waveOutUnprepareHeader(hwo, self.hdr, size_of::<WAVEHDR>() as u32);
            }
        }
        unsafe {
            drop(Box::from_raw(self.hdr));
            let slice = std::ptr::slice_from_raw_parts_mut(self.data_ptr, self.data_len);
            drop(Box::from_raw(slice));
        }
    }
}

struct OutWorkerHandle {
    tx: Sender<OutCmd>,
    thread_id: u32,
    thread: Option<JoinHandle<()>>,
}

impl OutWorkerHandle {
    fn wake(&self) {
        if self.thread_id != 0 {
            unsafe {
                let _ = PostThreadMessageW(self.thread_id, WM_WAKE, WPARAM(0), LPARAM(0));
            }
        }
    }
}

/// Lazy-opened Win32 `waveOut` streaming player for 24 kHz mono 16-bit PCM
/// agent voice chunks with instant `waveOutReset` barge-in flushing.
pub struct WinVoiceOut {
    generation: Arc<AtomicU64>,
    worker: Option<OutWorkerHandle>,
    failed: bool,
}

impl WinVoiceOut {
    pub fn new() -> Self {
        WinVoiceOut {
            generation: Arc::new(AtomicU64::new(0)),
            worker: None,
            failed: false,
        }
    }

    fn ensure_started(&mut self) -> Option<&OutWorkerHandle> {
        if self.failed {
            return None;
        }
        if self.worker.is_none() {
            match self.spawn_worker() {
                Ok(w) => self.worker = Some(w),
                Err(_) => {
                    self.failed = true;
                    return None;
                }
            }
        }
        self.worker.as_ref()
    }

    fn spawn_worker(&self) -> Result<OutWorkerHandle, String> {
        let (tx, rx) = mpsc::channel::<OutCmd>();
        let (ready_tx, ready_rx) = mpsc::channel::<Result<u32, String>>();
        let epoch = self.generation.clone();

        let handle = thread::Builder::new()
            .name("freefall-win-voice-out".into())
            .spawn(move || {
                voice_out_worker(rx, epoch, ready_tx);
            })
            .map_err(|e| format!("could not spawn Windows voice_out thread: {e}"))?;

        match ready_rx.recv_timeout(Duration::from_secs(3)) {
            Ok(Ok(thread_id)) => Ok(OutWorkerHandle {
                tx,
                thread_id,
                thread: Some(handle),
            }),
            Ok(Err(e)) => {
                let _ = handle.join();
                Err(e)
            }
            Err(_) => {
                let _ = tx.send(OutCmd::Quit);
                Err("timed out opening Windows audio output".into())
            }
        }
    }
}

impl Default for WinVoiceOut {
    fn default() -> Self {
        Self::new()
    }
}

impl VoiceOut for WinVoiceOut {
    fn play_pcm(&mut self, pcm: &[u8]) {
        if pcm.is_empty() {
            return;
        }
        let epoch = self.generation.load(Ordering::Relaxed);
        if let Some(w) = self.ensure_started() {
            let _ = w.tx.send(OutCmd::Play(epoch, pcm.to_vec()));
            w.wake();
        }
    }

    fn flush(&mut self) {
        let new_gen = self.generation.fetch_add(1, Ordering::Relaxed) + 1;
        if let Some(w) = &self.worker {
            let _ = w.tx.send(OutCmd::Flush(new_gen));
            w.wake();
        }
    }
}

impl Drop for WinVoiceOut {
    fn drop(&mut self) {
        self.generation.fetch_add(1, Ordering::Relaxed);
        if let Some(mut w) = self.worker.take() {
            let _ = w.tx.send(OutCmd::Quit);
            if w.thread_id != 0 {
                unsafe {
                    let _ = PostThreadMessageW(w.thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
                }
            }
            if let Some(h) = w.thread.take() {
                let _ = h.join();
            }
        }
    }
}

fn reclaim_done(hwo: HWAVEOUT, in_flight: &mut VecDeque<OutBlock>) {
    while in_flight.front().is_some_and(OutBlock::is_done) {
        if let Some(block) = in_flight.pop_front() {
            unsafe { block.free(hwo) };
        }
    }
}

fn reset_and_drain(hwo: HWAVEOUT, in_flight: &mut VecDeque<OutBlock>) {
    unsafe {
        let _ = waveOutReset(hwo);
    }
    while let Some(block) = in_flight.pop_front() {
        unsafe { block.free(hwo) };
    }
}

fn voice_out_worker(
    rx: Receiver<OutCmd>,
    generation: Arc<AtomicU64>,
    ready_tx: Sender<Result<u32, String>>,
) {
    let mut msg = MSG::default();
    unsafe {
        let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
    }
    let tid = unsafe { GetCurrentThreadId() };

    let fmt = pcm_format();
    let mut hwo = HWAVEOUT::default();
    let open_res = unsafe {
        waveOutOpen(
            Some(&mut hwo),
            WAVE_MAPPER,
            &fmt,
            Some(tid as usize),
            None,
            CALLBACK_THREAD,
        )
    };
    if open_res != MMSYSERR_NOERROR {
        let _ = ready_tx.send(Err(format!("waveOutOpen failed (code {open_res})")));
        return;
    }

    let _ = ready_tx.send(Ok(tid));

    let mut in_flight: VecDeque<OutBlock> = VecDeque::new();
    let mut active_gen = generation.load(Ordering::Relaxed);
    let mut quit = false;

    while !quit && unsafe { GetMessageW(&mut msg, None, 0, 0) }.0 > 0 {
        reclaim_done(hwo, &mut in_flight);
        loop {
            match rx.try_recv() {
                Ok(OutCmd::Quit) => {
                    quit = true;
                    break;
                }
                Ok(OutCmd::Flush(new_gen)) => {
                    active_gen = active_gen.max(new_gen);
                    reset_and_drain(hwo, &mut in_flight);
                }
                Ok(OutCmd::Play(epoch, pcm)) => {
                    let cur = generation.load(Ordering::Relaxed);
                    if epoch < cur || epoch < active_gen {
                        continue;
                    }
                    let mut block = OutBlock::from_pcm(pcm);
                    let prep = unsafe { waveOutPrepareHeader(hwo, block.hdr, size_of::<WAVEHDR>() as u32) };
                    if prep != MMSYSERR_NOERROR {
                        unsafe { block.free(hwo) };
                        continue;
                    }
                    block.prepared = true;
                    let write = unsafe { waveOutWrite(hwo, block.hdr, size_of::<WAVEHDR>() as u32) };
                    if write != MMSYSERR_NOERROR {
                        unsafe { block.free(hwo) };
                        continue;
                    }
                    in_flight.push_back(block);
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    quit = true;
                    break;
                }
            }
        }
        if !quit {
            let latest = generation.load(Ordering::Relaxed);
            if latest > active_gen {
                active_gen = latest;
                reset_and_drain(hwo, &mut in_flight);
            }
        }
    }

    reset_and_drain(hwo, &mut in_flight);
    unsafe {
        let _ = waveOutClose(hwo);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunk_sizing_matches_40ms_at_24khz_pcm16_mono() {
        assert_eq!(SAMPLE_RATE, 24_000);
        assert_eq!(CHUNK_SAMPLES, 960);
        assert_eq!(CHUNK_BYTES, 1920);
        let fmt = pcm_format();
        let channels = fmt.nChannels;
        let rate = fmt.nSamplesPerSec;
        let bps = fmt.wBitsPerSample;
        let avg = fmt.nAvgBytesPerSec;
        let align = fmt.nBlockAlign;
        assert_eq!((channels, rate, bps, align, avg), (1, 24_000, 16, 2, 48_000));
    }

    #[test]
    fn rms_level_maps_silence_mid_and_full_scale() {
        assert_eq!(rms_level_db(&[]), 0.0);
        assert_eq!(rms_level_db(&[0u8; 64]), 0.0);

        // Full-scale square wave (+32767 / -32768) is ~0 dBFS -> ~1.0.
        let full: Vec<u8> = (0..200)
            .flat_map(|i| {
                let s: i16 = if i % 2 == 0 { 32767 } else { -32768 };
                s.to_le_bytes()
            })
            .collect();
        assert!(rms_level_db(&full) > 0.99);

        // -20 dBFS (~3277 amplitude) -> (-20 + 50) / 50 = 0.60.
        let mid: Vec<u8> = (0..200).flat_map(|_| 3277_i16.to_le_bytes()).collect();
        let lvl = rms_level_db(&mid);
        assert!((lvl - 0.60).abs() < 0.02, "expected ~0.60, got {lvl}");

        // Below -50 dBFS (< ~103 amplitude) clamps to 0.0.
        let quiet: Vec<u8> = (0..200).flat_map(|_| 50_i16.to_le_bytes()).collect();
        assert_eq!(rms_level_db(&quiet), 0.0);
    }

    #[test]
    fn lazy_voice_out_drops_cleanly_without_audio() {
        let mut vo = WinVoiceOut::new();
        vo.flush();
        vo.play_pcm(&[]);
        drop(vo);
    }
}
