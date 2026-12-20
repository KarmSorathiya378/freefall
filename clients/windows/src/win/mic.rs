//! WinMM capture from the default input, in 20 ms PCM16 chunks.
//! Completions go to the worker thread's message queue. Only returned buffers
//! are read, so slow network or screen capture cannot grow an audio queue.

use std::cell::UnsafeCell;
use std::time::{Duration, Instant};

use windows::Win32::Media::Audio::{
    CALLBACK_THREAD, HWAVEIN, WAVE_FORMAT_PCM, WAVE_MAPPER, WAVEFORMATEX, WAVEHDR, WAVERR_BADFORMAT, waveInAddBuffer,
    waveInClose, waveInGetErrorTextW, waveInOpen, waveInPrepareHeader, waveInReset, waveInStart, waveInUnprepareHeader,
};
use windows::Win32::Media::{MM_WIM_DATA, MM_WIM_OPEN};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::WindowsAndMessaging::{MSG, PM_NOREMOVE, PM_REMOVE, PeekMessageW};
use windows::core::PSTR;

const RATE: u32 = 24_000;
const DEVICE_RATE: u32 = 48_000;
const MAX_BYTES: usize = (DEVICE_RATE / 50 * 2) as usize;
const HEADER_SIZE: u32 = size_of::<WAVEHDR>() as u32;

struct Packet {
    header: UnsafeCell<WAVEHDR>,
    samples: UnsafeCell<[u8; MAX_BYTES]>,
    prepared: bool,
}

impl Packet {
    fn new() -> Self {
        Self {
            header: UnsafeCell::new(WAVEHDR::default()),
            samples: UnsafeCell::new([0; MAX_BYTES]),
            prepared: false,
        }
    }
}

pub struct Microphone {
    handle: HWAVEIN,
    packets: Box<[Packet]>,
    rate: u32,
    last_data: Instant,
}

fn open(rate: u32, thread: usize) -> Result<HWAVEIN, u32> {
    let format = WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_PCM as u16,
        nChannels: 1,
        nSamplesPerSec: rate,
        nAvgBytesPerSec: rate * 2,
        nBlockAlign: 2,
        wBitsPerSample: 16,
        cbSize: 0,
    };
    let mut handle = HWAVEIN::default();
    // SAFETY: format and output pointer are valid for the call, and the
    // current worker has created its thread message queue.
    let status = unsafe {
        waveInOpen(
            Some(&mut handle),
            WAVE_MAPPER,
            &format,
            Some(thread),
            None,
            CALLBACK_THREAD,
        )
    };
    if status == 0 { Ok(handle) } else { Err(status) }
}

fn audio_result(status: u32, what: &str) -> Result<(), String> {
    if status == 0 {
        return Ok(());
    }
    let mut message = [0u16; 256];
    // SAFETY: WinMM writes into the supplied UTF-16 buffer.
    if unsafe { waveInGetErrorTextW(status, &mut message) } == 0 {
        let len = message.iter().position(|n| *n == 0).unwrap_or(message.len());
        return Err(format!(
            "Microphone {what}: {}",
            String::from_utf16_lossy(&message[..len])
        ));
    }
    Err(format!("Microphone {what}: Windows error {status}"))
}

fn next_notice(flags: windows::Win32::UI::WindowsAndMessaging::PEEK_MESSAGE_REMOVE_TYPE) -> Option<MSG> {
    let mut message = MSG::default();
    // SAFETY: valid message pointer, with just this thread's WinMM events selected.
    unsafe { PeekMessageW(&mut message, None, MM_WIM_OPEN, MM_WIM_DATA, flags) }
        .as_bool()
        .then_some(message)
}

impl Microphone {
    pub fn start() -> Result<Self, String> {
        // Peeking initializes this worker's message queue for CALLBACK_THREAD.
        let _ = next_notice(PM_NOREMOVE);
        let thread = unsafe { GetCurrentThreadId() } as usize;
        let (handle, rate) = match open(RATE, thread) {
            Err(WAVERR_BADFORMAT) => (open(DEVICE_RATE, thread), DEVICE_RATE),
            result => (result, RATE),
        };
        let handle = match handle {
            Ok(handle) => handle,
            Err(status) => return Err(audio_result(status, "could not open the default input").unwrap_err()),
        };
        let mut mic = Self {
            handle,
            packets: (0..8).map(|_| Packet::new()).collect(),
            rate,
            last_data: Instant::now(),
        };
        for packet in &mut mic.packets {
            // SAFETY: the boxed slice keeps these addresses stable. This
            // packet lives until the device resets and unprepares it.
            unsafe {
                (*packet.header.get()).lpData = PSTR(packet.samples.get().cast());
                (*packet.header.get()).dwBufferLength = rate / 50 * 2;
                audio_result(waveInPrepareHeader(handle, packet.header.get(), HEADER_SIZE), "prepare")?;
                packet.prepared = true;
                audio_result(waveInAddBuffer(handle, packet.header.get(), HEADER_SIZE), "queue")?;
            }
        }
        // SAFETY: the handle is open and all buffers are queued.
        audio_result(unsafe { waveInStart(handle) }, "start")?;
        Ok(mic)
    }

    pub fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, String> {
        while let Some(notice) = next_notice(PM_REMOVE) {
            if notice.message != MM_WIM_DATA || notice.wParam.0 != self.handle.0 as usize {
                continue;
            }
            let Some(packet) = self.packets.iter().find(|p| p.header.get() as isize == notice.lParam.0) else {
                continue;
            };
            // SAFETY: the posted completion returns exclusive access to this
            // buffer until we queue it again below.
            let pcm = unsafe {
                let n = ((*packet.header.get()).dwBytesRecorded as usize).min(MAX_BYTES) & !1;
                let samples = &(&*packet.samples.get())[..n];
                if self.rate == RATE {
                    samples.to_vec()
                } else {
                    // Average pairs when the device only accepts 48 kHz.
                    samples
                        .chunks_exact(4)
                        .flat_map(|pair| {
                            let a = i32::from(i16::from_le_bytes([pair[0], pair[1]]));
                            let b = i32::from(i16::from_le_bytes([pair[2], pair[3]]));
                            (((a + b) / 2) as i16).to_le_bytes()
                        })
                        .collect()
                }
            };
            // SAFETY: we have copied the returned buffer and may queue it again.
            audio_result(
                unsafe { waveInAddBuffer(self.handle, packet.header.get(), HEADER_SIZE) },
                "queue",
            )?;
            if !pcm.is_empty() {
                self.last_data = Instant::now();
                return Ok(Some(pcm));
            }
        }
        if self.last_data.elapsed() > Duration::from_secs(2) {
            return Err("The microphone stopped delivering audio. Check the default Windows input device.".into());
        }
        Ok(None)
    }
}

impl Drop for Microphone {
    fn drop(&mut self) {
        // SAFETY: reset returns all queued buffers before unpreparing them.
        // If a faulty driver retains a buffer, leave its backing memory valid.
        unsafe {
            let _ = waveInReset(self.handle);
            let mut retained = false;
            for packet in &self.packets {
                if packet.prepared && waveInUnprepareHeader(self.handle, packet.header.get(), HEADER_SIZE) != 0 {
                    retained = true;
                }
            }
            let _ = waveInClose(self.handle);
            if retained {
                std::mem::forget(std::mem::take(&mut self.packets));
            }
        }
        while next_notice(PM_REMOVE).is_some() {}
    }
}
