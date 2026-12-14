// Language: en-GB
//! Bounded Windows PCM playback. The device's consumed samples are the clock;
//! decoded bytes are never mistaken for audio that has actually been heard.
use std::{
    ffi::c_void,
    io::Read,
    mem::size_of,
    ptr,
    sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    thread,
    time::{Duration, Instant},
};

pub const SAMPLE_RATE: u32 = 48_000;
const CHANNELS: u16 = 2;
const FRAME_BYTES: usize = 4;
const BUFFER_FRAMES: usize = 960;
const BUFFER_COUNT: usize = 4;
const DONE: u32 = 1;

#[derive(Default)]
pub struct AudioClock {
    pub ready: AtomicBool,
    pub released: AtomicBool,
    pub finished: AtomicBool,
    micros: AtomicU64,
}
impl AudioClock {
    pub fn seconds(&self) -> f64 {
        self.micros.load(Ordering::Acquire) as f64 / 1_000_000.0
    }
    pub fn release(&self) {
        self.released.store(true, Ordering::Release);
    }
    fn update(&self, frames: u64) {
        self.micros.store(
            frames.saturating_mul(1_000_000) / SAMPLE_RATE as u64,
            Ordering::Release,
        );
    }
}

#[repr(C)]
struct WaveFormat {
    tag: u16,
    channels: u16,
    samples: u32,
    bytes_per_second: u32,
    block_align: u16,
    bits: u16,
    extra: u16,
}
#[repr(C)]
struct WaveHeader {
    data: *mut u8,
    length: u32,
    recorded: u32,
    user: usize,
    flags: u32,
    loops: u32,
    next: *mut WaveHeader,
    reserved: usize,
}
#[repr(C)]
struct WaveTime {
    kind: u32,
    value: [u32; 2],
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PositionUnit {
    Samples,
    Bytes,
    Milliseconds,
}

#[derive(Clone, Copy)]
struct Position {
    unit: PositionUnit,
    value: u32,
}

#[derive(Default)]
struct PositionCounter {
    previous: Option<Position>,
    frames: u64,
    remaining_bytes: u64,
}
impl PositionCounter {
    fn update(&mut self, position: Position) -> u64 {
        let previous = self.previous.replace(position);
        let delta = match previous {
            Some(previous) if previous.unit == position.unit => {
                position.value.wrapping_sub(previous.value)
            }
            Some(_) => {
                // A driver may change the requested clock format. Establish a
                // baseline in its new units without inventing elapsed time.
                self.remaining_bytes = 0;
                return self.frames;
            }
            None => position.value,
        } as u64;
        let frames = match position.unit {
            PositionUnit::Samples => delta,
            PositionUnit::Bytes => {
                let bytes = self.remaining_bytes + delta;
                self.remaining_bytes = bytes % FRAME_BYTES as u64;
                bytes / FRAME_BYTES as u64
            }
            PositionUnit::Milliseconds => delta * SAMPLE_RATE as u64 / 1000,
        };
        self.frames = self.frames.saturating_add(frames);
        self.frames
    }
}
#[link(name = "winmm")]
unsafe extern "system" {
    fn waveOutOpen(
        handle: *mut *mut c_void,
        device: u32,
        format: *const WaveFormat,
        callback: usize,
        instance: usize,
        flags: u32,
    ) -> u32;
    fn waveOutPrepareHeader(handle: *mut c_void, header: *mut WaveHeader, bytes: u32) -> u32;
    fn waveOutUnprepareHeader(handle: *mut c_void, header: *mut WaveHeader, bytes: u32) -> u32;
    fn waveOutWrite(handle: *mut c_void, header: *mut WaveHeader, bytes: u32) -> u32;
    fn waveOutPause(handle: *mut c_void) -> u32;
    fn waveOutRestart(handle: *mut c_void) -> u32;
    fn waveOutReset(handle: *mut c_void) -> u32;
    fn waveOutClose(handle: *mut c_void) -> u32;
    fn waveOutGetPosition(handle: *mut c_void, time: *mut WaveTime, bytes: u32) -> u32;
}

struct Buffer {
    bytes: Vec<u8>,
    header: Box<WaveHeader>,
    prepared: bool,
}
struct Device {
    handle: *mut c_void,
    buffers: Vec<Buffer>,
}
impl Device {
    fn open() -> Result<Self, String> {
        let format = WaveFormat {
            tag: 1,
            channels: CHANNELS,
            samples: SAMPLE_RATE,
            bytes_per_second: SAMPLE_RATE * FRAME_BYTES as u32,
            block_align: FRAME_BYTES as u16,
            bits: 16,
            extra: 0,
        };
        let mut handle = ptr::null_mut();
        let status = unsafe { waveOutOpen(&mut handle, u32::MAX, &format, 0, 0, 0) };
        if status != 0 {
            return Err(format!(
                "Audio output could not be opened (Windows audio error {status}). Choose another output device in Windows or mute preview."
            ));
        }
        let mut device = Self {
            handle,
            buffers: Vec::with_capacity(BUFFER_COUNT),
        };
        for _ in 0..BUFFER_COUNT {
            let mut bytes = vec![0; BUFFER_FRAMES * FRAME_BYTES];
            let header = Box::new(WaveHeader {
                data: bytes.as_mut_ptr(),
                length: bytes.len() as u32,
                recorded: 0,
                user: 0,
                flags: 0,
                loops: 0,
                next: ptr::null_mut(),
                reserved: 0,
            });
            device.buffers.push(Buffer {
                bytes,
                header,
                prepared: false,
            });
        }
        let status = unsafe { waveOutPause(handle) };
        if status != 0 {
            return Err(format!(
                "Audio output could not be paused for synchronisation ({status})."
            ));
        }
        Ok(device)
    }
    fn position(&self) -> Result<Position, String> {
        let mut time = WaveTime {
            kind: 2,
            value: [0; 2],
        }; // TIME_SAMPLES
        let status =
            unsafe { waveOutGetPosition(self.handle, &mut time, size_of::<WaveTime>() as u32) };
        if status != 0 {
            return Err(format!(
                "Audio playback position is unavailable ({status})."
            ));
        }
        let unit = match time.kind {
            2 => PositionUnit::Samples,
            4 => PositionUnit::Bytes,
            1 => PositionUnit::Milliseconds,
            _ => return Err("The audio device returned an unsupported playback clock.".into()),
        };
        Ok(Position {
            unit,
            value: time.value[0],
        })
    }
}
impl Drop for Device {
    fn drop(&mut self) {
        // Reset first: every pending buffer is returned before its allocation
        // and header are freed. Nothing owned by Windows outlives this worker.
        let reset = unsafe { waveOutReset(self.handle) };
        let deadline = Instant::now() + Duration::from_millis(250);
        let mut released = reset == 0;
        if released {
            for buffer in &mut self.buffers {
                while buffer.prepared {
                    let status = unsafe {
                        waveOutUnprepareHeader(
                            self.handle,
                            &mut *buffer.header,
                            size_of::<WaveHeader>() as u32,
                        )
                    };
                    if status == 0 {
                        buffer.prepared = false;
                        break;
                    }
                    if status != 33 || Instant::now() >= deadline {
                        released = false;
                        break;
                    } // WAVERR_STILLPLAYING
                    thread::sleep(Duration::from_millis(5));
                }
            }
        }
        if released && unsafe { waveOutClose(self.handle) } == 0 {
            return;
        }
        // A faulty driver may retain these raw pointers after reset/unprepare
        // fails. Keep its handle and allocations alive rather than risk a use
        // after free. The retained allocation is strictly bounded to 80 ms.
        std::mem::forget(std::mem::take(&mut self.buffers));
    }
}

fn read_buffer(reader: &mut impl Read, bytes: &mut [u8]) -> Result<usize, String> {
    let mut read = 0;
    while read < bytes.len() {
        match reader.read(&mut bytes[read..]) {
            Ok(0) => break,
            Ok(count) => read += count,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => return Err(format!("Read preview sound: {error}")),
        }
    }
    if read % FRAME_BYTES != 0 {
        return Err("The audio decoder returned an incomplete PCM sample.".into());
    }
    Ok(read)
}

pub fn scale_pcm(bytes: &mut [u8], percent: u32) {
    let percent = percent.min(100) as i32;
    if percent == 100 {
        return;
    }
    for sample in bytes.as_chunks_mut::<2>().0 {
        let value = i16::from_le_bytes([sample[0], sample[1]]) as i32;
        sample.copy_from_slice(&((value * percent / 100) as i16).to_le_bytes());
    }
}

pub fn play(
    mut reader: impl Read,
    cancel: &AtomicBool,
    clock: &AudioClock,
    volume: &AtomicU32,
) -> Result<(), String> {
    let mut device = Device::open()?;
    let mut eof = false;
    let mut started = false;
    let mut active = 0usize;
    let mut counter = PositionCounter::default();
    let mut last_progress = Instant::now();
    while !cancel.load(Ordering::Acquire) {
        let mut queued = false;
        for buffer in &mut device.buffers {
            if buffer.prepared && unsafe { ptr::read_volatile(&buffer.header.flags) } & DONE != 0 {
                let status = unsafe {
                    waveOutUnprepareHeader(
                        device.handle,
                        &mut *buffer.header,
                        size_of::<WaveHeader>() as u32,
                    )
                };
                if status != 0 {
                    return Err(format!(
                        "A preview audio buffer could not be released ({status})."
                    ));
                }
                buffer.prepared = false;
                active = active.saturating_sub(1);
            }
            if !buffer.prepared && !eof {
                let read = read_buffer(&mut reader, &mut buffer.bytes)?;
                if cancel.load(Ordering::Acquire) {
                    break;
                }
                if read == 0 {
                    eof = true;
                    break;
                }
                // Scale only this stream's PCM. Changing a device mixer volume
                // could affect unrelated applications on older audio drivers.
                scale_pcm(&mut buffer.bytes[..read], volume.load(Ordering::Acquire));
                buffer.header.length = read as u32;
                buffer.header.flags = 0;
                let status = unsafe {
                    waveOutPrepareHeader(
                        device.handle,
                        &mut *buffer.header,
                        size_of::<WaveHeader>() as u32,
                    )
                };
                if status != 0 {
                    return Err(format!(
                        "A preview audio buffer could not be prepared ({status})."
                    ));
                }
                buffer.prepared = true;
                let status = unsafe {
                    waveOutWrite(
                        device.handle,
                        &mut *buffer.header,
                        size_of::<WaveHeader>() as u32,
                    )
                };
                if status != 0 {
                    return Err(format!(
                        "A preview audio buffer could not be queued ({status})."
                    ));
                }
                active += 1;
                queued = true;
            }
        }
        if queued {
            clock.ready.store(true, Ordering::Release);
        }
        if clock.ready.load(Ordering::Acquire) && clock.released.load(Ordering::Acquire) && !started
        {
            let status = unsafe { waveOutRestart(device.handle) };
            if status != 0 {
                return Err(format!("Preview audio could not start ({status})."));
            }
            started = true;
            last_progress = Instant::now();
        }
        if started {
            let previous = counter.frames;
            let consumed = counter.update(device.position()?);
            clock.update(consumed);
            if consumed > previous {
                last_progress = Instant::now();
            }
            if active > 0 && last_progress.elapsed() > Duration::from_secs(10) {
                return Err("The audio device stopped advancing. Preview was stopped to keep sound and pictures in sync.".into());
            }
        }
        if eof && active == 0 {
            clock.finished.store(true, Ordering::Release);
            return Ok(());
        }
        thread::sleep(Duration::from_millis(4));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn clock_uses_consumed_samples_not_queued_data() {
        let clock = AudioClock::default();
        assert_eq!(clock.seconds(), 0.0);
        clock.update(24_000);
        assert_eq!(clock.seconds(), 0.5);
        assert!(!clock.released.load(Ordering::Acquire));
        clock.release();
        assert!(clock.released.load(Ordering::Acquire));
    }
    #[test]
    fn byte_clock_wraps_before_conversion_to_frames() {
        let mut counter = PositionCounter::default();
        let before = counter.update(Position {
            unit: PositionUnit::Bytes,
            value: u32::MAX - 3,
        });
        assert_eq!(
            counter.update(Position {
                unit: PositionUnit::Bytes,
                value: 0
            }),
            before + 1
        );
    }
    #[test]
    fn sample_clock_wraps_without_losing_consumed_frames() {
        let mut counter = PositionCounter::default();
        let before = counter.update(Position {
            unit: PositionUnit::Samples,
            value: u32::MAX,
        });
        assert_eq!(
            counter.update(Position {
                unit: PositionUnit::Samples,
                value: 1
            }),
            before + 2
        );
    }
    #[test]
    fn millisecond_clock_converts_native_deltas_and_wraps() {
        let mut counter = PositionCounter::default();
        assert_eq!(
            counter.update(Position {
                unit: PositionUnit::Milliseconds,
                value: 250
            }),
            12_000
        );
        let before = counter.update(Position {
            unit: PositionUnit::Milliseconds,
            value: u32::MAX,
        });
        assert_eq!(
            counter.update(Position {
                unit: PositionUnit::Milliseconds,
                value: 1
            }),
            before + 96
        );
    }
    #[test]
    fn clock_format_changes_rebase_without_elapsed_jumps() {
        let mut counter = PositionCounter::default();
        assert_eq!(
            counter.update(Position {
                unit: PositionUnit::Samples,
                value: 48_000
            }),
            48_000
        );
        assert_eq!(
            counter.update(Position {
                unit: PositionUnit::Bytes,
                value: 192_192
            }),
            48_000
        );
        assert_eq!(
            counter.update(Position {
                unit: PositionUnit::Bytes,
                value: 192_384
            }),
            48_048
        );
        assert_eq!(
            counter.update(Position {
                unit: PositionUnit::Milliseconds,
                value: 1003
            }),
            48_048
        );
        assert_eq!(
            counter.update(Position {
                unit: PositionUnit::Milliseconds,
                value: 1004
            }),
            48_096
        );
    }
    #[test]
    fn partial_pcm_frames_are_rejected() {
        assert!(read_buffer(&mut std::io::Cursor::new(vec![0; 7]), &mut [0; 16]).is_err());
        assert_eq!(
            read_buffer(&mut std::io::Cursor::new(vec![0; 8]), &mut [0; 16]).unwrap(),
            8
        );
    }
    #[test]
    fn volume_scaling_preserves_sign_and_never_overflows() {
        let mut pcm = [0, 128, 255, 127];
        scale_pcm(&mut pcm, 50);
        assert_eq!(i16::from_le_bytes([pcm[0], pcm[1]]), -16_384);
        assert_eq!(i16::from_le_bytes([pcm[2], pcm[3]]), 16_383);
        scale_pcm(&mut pcm, 0);
        assert_eq!(pcm, [0; 4]);
    }
    #[test]
    fn memory_is_bounded_to_eighty_ms_of_pcm() {
        assert_eq!(BUFFER_COUNT * BUFFER_FRAMES * FRAME_BYTES, 15_360);
    }
}
