//! Exercise this crate's generated symbols, not a second test-only export.
#![allow(unsafe_code, reason = "act as a synchronous libretro C frontend")]

use native_core::{Core, bus::BIOS_NAME};
use retroflux_libretro_export::sys;
use retroflux_sdk::{
    AnalogAxis, AnalogStick, AvInfo, Button, Control, CoreError, Load, NativeSession, Step,
    StereoSample,
};

mod controllers;
mod enhanced;
use retroflux_test_host::{PixelFormat, TestHost};
use std::cell::{Cell, RefCell};
use std::ffi::{CString, c_char, c_void};
use std::path::{Path, PathBuf};
use std::{ptr, slice};

// SAFETY: export_core! checks these entry points against the pinned bindings.
unsafe extern "C" {
    fn retro_set_environment(cb: sys::retro_environment_t);
    fn retro_set_video_refresh(cb: sys::retro_video_refresh_t);
    fn retro_set_audio_sample_batch(cb: sys::retro_audio_sample_batch_t);
    fn retro_set_input_poll(cb: sys::retro_input_poll_t);
    fn retro_set_input_state(cb: sys::retro_input_state_t);
    fn retro_init();
    fn retro_load_game(game: *const sys::retro_game_info) -> bool;
    fn retro_get_system_av_info(out: *mut sys::retro_system_av_info);
    fn retro_run();
    fn retro_reset();
    fn retro_get_memory_size(id: u32) -> usize;
    fn retro_get_memory_data(id: u32) -> *mut c_void;
    fn retro_serialize_size() -> usize;
    fn retro_serialize(data: *mut c_void, len: usize) -> bool;
    fn retro_unserialize(data: *const c_void, len: usize) -> bool;
    fn retro_unload_game();
    fn retro_deinit();
}

#[derive(Default, PartialEq)]
struct Output {
    frames: usize,
    raster: (u32, u32, usize),
    pixels: Vec<u8>,
    audio: Vec<[i16; 2]>,
}

thread_local! {
    static DIRECTORY: Cell<*const c_char> = const { Cell::new(ptr::null()) };
    static FRONTEND_AV: Cell<Option<sys::retro_system_av_info>> = const { Cell::new(None) };
    static DRIVE: Cell<Option<sys::retro_disk_control_callback>> = const { Cell::new(None) };
    static DISC: Cell<Option<&'static std::ffi::CStr>> = const { Cell::new(None) };
    static PAD: Cell<u16> = const { Cell::new(0) };
    static OUTPUT: RefCell<Output> = RefCell::default();
}

unsafe extern "C" fn environment(cmd: u32, data: *mut c_void) -> bool {
    // SAFETY: command-specific ABI payloads, borrowed for this callback only.
    unsafe {
        match cmd {
            sys::RETRO_ENVIRONMENT_SET_DISK_CONTROL_INTERFACE => {
                DRIVE.set(Some(*data.cast::<sys::retro_disk_control_callback>()));
                true
            }
            sys::RETRO_ENVIRONMENT_GET_VARIABLE_UPDATE if DISC.get().is_some() => {
                data.cast::<bool>().write(true);
                true
            }
            sys::RETRO_ENVIRONMENT_GET_VARIABLE if DISC.get().is_some() => {
                let var = &mut *data.cast::<sys::retro_variable>();
                if std::ffi::CStr::from_ptr(var.key) != c"retroflux_psx_disc" {
                    return false;
                }
                var.value = DISC.get().unwrap().as_ptr();
                true
            }
            sys::RETRO_ENVIRONMENT_GET_VARIABLE if enhanced::ACTIVE.get() => {
                let var = &mut *data.cast::<sys::retro_variable>();
                let Some(value) = enhanced::value(std::ffi::CStr::from_ptr(var.key)) else {
                    return false;
                };
                var.value = value.as_ptr();
                true
            }
            sys::RETRO_ENVIRONMENT_GET_VARIABLE if controllers::ACTIVE.get() => {
                let var = &mut *data.cast::<sys::retro_variable>();
                var.value = match std::ffi::CStr::from_ptr(var.key).to_bytes() {
                    b"retroflux_psx_pad1" | b"retroflux_psx_pad2" => c"dualshock",
                    b"retroflux_psx_analog_toggle" => c"enabled",
                    b"retroflux_psx_analog_toggle_combo" => c"l3+r3",
                    b"retroflux_psx_analog_toggle_hold" => c"0",
                    _ => return false,
                }
                .as_ptr();
                true
            }
            sys::RETRO_ENVIRONMENT_GET_RUMBLE_INTERFACE if controllers::ACTIVE.get() => {
                (*data.cast::<sys::retro_rumble_interface>()).set_rumble_state =
                    Some(controllers::rumble);
                true
            }
            sys::RETRO_ENVIRONMENT_GET_SYSTEM_DIRECTORY => {
                data.cast::<*const c_char>().write(DIRECTORY.get());
                true
            }
            sys::RETRO_ENVIRONMENT_SET_PIXEL_FORMAT => {
                *data.cast::<sys::retro_pixel_format>() == sys::RETRO_PIXEL_FORMAT_XRGB8888
            }
            sys::RETRO_ENVIRONMENT_SET_GEOMETRY => {
                let Some(mut info) = FRONTEND_AV.get() else {
                    return false;
                };
                info.geometry = *data.cast::<sys::retro_game_geometry>();
                FRONTEND_AV.set(Some(info));
                true
            }
            sys::RETRO_ENVIRONMENT_SET_SYSTEM_AV_INFO => {
                FRONTEND_AV.set(Some(*data.cast::<sys::retro_system_av_info>()));
                true
            }
            _ => false,
        }
    }
}

extern "C" fn poll() {}
extern "C" fn input(port: u32, device: u32, index: u32, id: u32) -> i16 {
    if controllers::ACTIVE.get() {
        return controllers::input(port, device, index, id);
    }
    i16::from(
        (port, device, index) == (0, sys::RETRO_DEVICE_JOYPAD, 0)
            && id < 16
            && PAD.get() & (1 << id) != 0,
    )
}

unsafe extern "C" fn video(data: *const c_void, w: u32, h: u32, pitch: usize) {
    OUTPUT.with_borrow_mut(|out| {
        out.frames += 1;
        out.raster = (w, h, pitch);
        if !data.is_null() && pitch == w as usize * 4 {
            // SAFETY: tightly packed XRGB8888 rows live through this callback.
            let bytes = unsafe { slice::from_raw_parts(data.cast(), pitch * h as usize) };
            out.pixels.extend_from_slice(bytes);
        }
    });
}

unsafe extern "C" fn audio(data: *const i16, count: usize) -> usize {
    if count != 0 {
        // SAFETY: the batch contains count interleaved stereo pairs.
        let pairs = unsafe { slice::from_raw_parts(data.cast(), count) };
        OUTPUT.with_borrow_mut(|out| out.audio.extend_from_slice(pairs));
    }
    count
}

fn options() -> Vec<(&'static str, &'static str)> {
    if enhanced::ACTIVE.get() {
        enhanced::options()
    } else {
        controllers::options().to_vec()
    }
}

fn load(path: &Path, bios: &[u8]) -> Result<TestHost<Core>, CoreError> {
    let session = NativeSession::<Core>::load(
        Load::path(path)
            .options(&options())
            .firmware(&[(BIOS_NAME, bios)]),
    )?;
    let path = CString::new(path.to_str().unwrap())?;
    let game = sys::retro_game_info {
        path: path.as_ptr(),
        data: ptr::null(),
        size: 0,
        meta: ptr::null(),
    };
    // SAFETY: live full path and game struct; one owner between init and deinit.
    unsafe { assert!(retro_load_game(&game)) };
    let av = session.av_info();
    assert_eq!((av.geometry.width, av.geometry.height), (320, 240));
    assert_eq!(session.system_ram().len(), 2 << 20);
    FRONTEND_AV.set(Some(export_av()));
    Ok(TestHost::recording(session))
}

fn export_av() -> sys::retro_system_av_info {
    let mut info = std::mem::MaybeUninit::uninit();
    // SAFETY: loaded export initializes the aligned output struct.
    unsafe {
        retro_get_system_av_info(info.as_mut_ptr());
        info.assume_init()
    }
}

fn assert_av(av: AvInfo, info: sys::retro_system_av_info) {
    let g = info.geometry;
    // The export advertises a fixed base; the callback carries the actual raster.
    let scale = if enhanced::ACTIVE.get() { 2 } else { 1 };
    assert_eq!(
        (g.base_width, g.base_height, g.max_width, g.max_height),
        (320, 240, 700 * scale, 576 * scale)
    );
    assert_eq!(Some(g.aspect_ratio), av.geometry.aspect_ratio);
    assert_eq!(info.timing.fps, av.frames_per_second);
    assert_eq!(info.timing.sample_rate, av.sample_rate_hz);
}

fn check_memory(id: u32, expected: &[u8]) {
    // SAFETY: consume the freshly queried snapshot before any other ABI call.
    unsafe {
        assert_eq!(retro_get_memory_size(id), expected.len());
        let data = retro_get_memory_data(id).cast::<u8>();
        assert!(!data.is_null());
        assert!(
            slice::from_raw_parts(data, expected.len()) == expected,
            "memory id {id}"
        );
    }
}

fn set_card(host: &mut TestHost<Core>, card: &[u8]) -> Result<(), CoreError> {
    host.restore_save_ram(card)?;
    // SAFETY: only the host writes this separate battery buffer between calls.
    unsafe {
        let id = sys::RETRO_MEMORY_SAVE_RAM;
        assert_eq!(retro_get_memory_size(id), card.len());
        let data = retro_get_memory_data(id).cast::<u8>();
        assert!(!data.is_null());
        ptr::copy_nonoverlapping(card.as_ptr(), data, card.len());
    }
    Ok(())
}

struct Checkpoint {
    native: Vec<u8>,
    export: Vec<u8>,
    card: Vec<u8>,
    av: AvInfo,
    pad: u16,
    output: Output,
}

fn capture(host: &mut TestHost<Core>) -> Result<Checkpoint, CoreError> {
    let card = host.save_ram()?;
    assert_eq!(card.len(), 128 << 10);
    check_memory(sys::RETRO_MEMORY_SAVE_RAM, &card);
    check_memory(sys::RETRO_MEMORY_SYSTEM_RAM, host.session().system_ram());
    let native = host.capture_state()?;
    assert!(!native.is_empty());
    let mut export = vec![0; native.len()];
    // SAFETY: exclusive, disjoint buffer of the advertised size.
    unsafe {
        assert_eq!(retro_serialize_size(), export.len());
        assert!(retro_serialize(export.as_mut_ptr().cast(), export.len()));
    }
    assert!(native == export, "serialized states differ");
    let av = host.session().av_info();
    assert_av(av, export_av());
    assert_av(av, FRONTEND_AV.get().unwrap());
    Ok(Checkpoint {
        native,
        export,
        card,
        av,
        pad: PAD.get(),
        output: OUTPUT.take(),
    })
}

fn step(host: &mut TestHost<Core>, frame: usize) -> Result<Checkpoint, CoreError> {
    let pad = ((frame % 2) as u16) << Button::Start.control().id;
    advance(host, frame, pad)?;
    capture(host)
}

fn advance(host: &mut TestHost<Core>, frame: usize, pad: u16) -> Result<(), CoreError> {
    PAD.set(pad);
    host.input.push(
        Button::ALL
            .into_iter()
            .map(Button::control)
            .filter(|c| pad & (1 << c.id) != 0)
            .map(|c| ((0, c), 1))
            .collect(),
    );
    let samples = host.audio.samples().len();
    let presentations = host.video.presentations();
    assert_eq!(host.run_frames(1)?, Step::Continue);
    // SAFETY: synchronous owner-thread call with live callbacks and loaded game.
    unsafe { retro_run() };
    let av = host.session().av_info();
    assert_av(av, FRONTEND_AV.get().unwrap());
    assert_eq!(host.video.presentations(), presentations + 1);
    OUTPUT.with_borrow(|out| {
        assert_eq!(out.frames, 1);
        let video = host.video.last_frame().unwrap();
        assert_eq!(video.format, PixelFormat::Xrgb8888);
        assert_eq!(out.raster, (video.width, video.height, video.pitch));
        assert_eq!(
            (video.width, video.height),
            (av.geometry.width, av.geometry.height)
        );
        assert!(out.pixels == video.data, "video frame {frame}");
        assert!(!out.audio.is_empty());
        assert!(
            out.audio == StereoSample::as_pairs(&host.audio.samples()[samples..]),
            "audio frame {frame}"
        );
    });
    Ok(())
}

fn replay(
    host: &mut TestHost<Core>,
    frame: usize,
    from: &Checkpoint,
    future: &[Checkpoint],
) -> Result<(), CoreError> {
    let mut edited = from.card.clone();
    edited[8192] ^= 1;
    set_card(host, &edited)?;
    host.restore_state(&from.export)?;
    // SAFETY: immutable native state is disjoint from the loaded export.
    unsafe {
        assert!(retro_unserialize(
            from.native.as_ptr().cast(),
            from.native.len()
        ))
    };
    let restored = capture(host)?;
    assert!(restored.native == from.native);
    assert!(
        restored.card == edited,
        "state-only restore replaced the card"
    );
    set_card(host, &from.card)?;
    for (offset, expected) in future.iter().enumerate() {
        let n = frame + offset + 1;
        advance(host, n, expected.pad)?;
        let actual = capture(host)?;
        assert_eq!(actual.av, expected.av);
        assert!(
            actual.output == expected.output,
            "replayed output frame {n}"
        );
        assert!(actual.card == expected.card, "replayed card frame {n}");
        assert!(actual.native == expected.native, "replayed state frame {n}");
    }
    Ok(())
}

fn recorded_branches(
    host: &mut TestHost<Core>,
    path: &Path,
    recording: &Path,
    open_after: Option<usize>,
) -> Result<(), CoreError> {
    let mut inputs = retroflux_recording::Replay::open(recording)?;
    let disc = std::fs::File::open(path)?;
    inputs.check_content(retroflux_recording::content_id(Some(disc))?)?;
    inputs.check_controllers(true)?;
    let frames = usize::try_from(inputs.remaining_frames())?;
    let mut n = 0;
    if frames < 2000 {
        return Err("expected a full gameplay recording".into());
    }
    let checkpoints = if let Some(open) = open_after {
        if !(5..=frames - 200).contains(&open) {
            return Err("need five frames before eject and 200 frames for tray and spin-up".into());
        }
        // Apply each command after its four-frame replay, never mid-branch.
        let close = open + 120;
        vec![
            (open - 4, Some(c"open")),
            (close - 4, Some(c"2")),
            (close + 1, None), // still spinning up
            (close + 70, None),
            (frames - 4, None),
        ]
    } else {
        vec![(921, None), (frames / 2, None), (frames - 4, None)]
    };
    // Adapter agreement alone cannot distinguish a real handoff from both
    // adapters sitting at the same prompt. Check the watched Beetle route.
    let mut reference = open_after
        .map(|_| std::fs::File::open(recording.with_extension("ram.b3")))
        .transpose()?;
    if let Some(file) = &reference {
        assert_eq!(
            file.metadata()?.len(),
            frames as u64 * 32,
            "RAM trace length"
        );
    }
    let mut next = |host: &mut TestHost<Core>, frame| -> Result<(), CoreError> {
        let [lo, hi, ..] = inputs.read_frame()?;
        advance(host, frame, u16::from_le_bytes([lo, hi]))?;
        if let Some(file) = &mut reference {
            let mut expected = [0; 32];
            std::io::Read::read_exact(file, &mut expected)?;
            let actual = blake3::hash(host.session().system_ram());
            assert_eq!(
                actual,
                blake3::Hash::from(expected),
                "Beetle RAM frame {frame}"
            );
        }
        Ok(())
    };
    for (at, command) in checkpoints {
        while n < at {
            n += 1;
            next(host, n)?;
            if n < at {
                OUTPUT.take();
            }
        }
        let origin = capture(host)?;
        let mut future = Vec::new();
        for _ in 0..4 {
            n += 1;
            next(host, n)?;
            future.push(capture(host)?);
        }
        for _ in 0..2 {
            replay(host, at, &origin, &future)?;
        }
        if let Some(value) = command {
            change(host, value)?;
        }
    }
    assert_eq!(inputs.remaining_frames(), 0);
    Ok(())
}

fn change(host: &mut TestHost<Core>, value: &'static std::ffi::CStr) -> Result<(), CoreError> {
    host.session_mut()
        .set_option("retroflux_psx_disc", value.to_str().unwrap())?;
    DISC.set(Some(value));
    Ok(())
}

struct LoadedDrive;
impl Drop for LoadedDrive {
    fn drop(&mut self) {
        DISC.set(None);
        // SAFETY: owner thread, outside the synchronous export calls.
        unsafe { retro_unload_game() };
    }
}

fn drive_controls(path: &Path, bios: &[u8], second: bool) -> Result<(), CoreError> {
    let mut host = load(path, bios)?;
    let _loaded = LoadedDrive;
    let initial = capture(&mut host)?;
    let mut card = initial.card.clone();
    card[8192] ^= 1;
    set_card(&mut host, &card)?;
    let drive = DRIVE.get().expect("registered disc controls");
    host.session_mut().set_disc_ejected(true)?;
    // SAFETY: loaded export on its owner thread, between frames.
    unsafe { assert!(drive.set_eject_state.unwrap()(true)) };
    let open = step(&mut host, 1)?;
    let still_open = step(&mut host, 2)?;
    host.session_mut().select_disc(None)?;
    host.session_mut().set_disc_ejected(false)?;
    // SAFETY: same live export. The count represents no disc in libretro.
    unsafe {
        let count = drive.get_num_images.unwrap()();
        assert!(drive.set_image_index.unwrap()(count));
        assert!(drive.set_eject_state.unwrap()(false));
    }
    let empty = step(&mut host, 3)?;
    let still_empty = step(&mut host, 4)?;
    change(&mut host, c"open")?;
    step(&mut host, 5)?;
    change(&mut host, if second { c"2" } else { c"1" })?;
    let inserted = step(&mut host, 6)?;
    let spinning = step(&mut host, 7)?;
    host.reset()?;
    // SAFETY: both sessions are loaded and no frame is in progress.
    unsafe { retro_reset() };
    let reset = capture(&mut host)?;
    assert_eq!(reset.native != initial.native, second);
    assert!(reset.card == card);
    // The frontend keeps reporting a disc even after restoring an empty drive.
    replay(&mut host, 1, &open, &[still_open])?;
    replay(&mut host, 3, &empty, &[still_empty])?;
    replay(&mut host, 6, &inserted, &[spinning])?;
    for n in 8..=78 {
        advance(&mut host, n, 0)?;
        OUTPUT.take();
    }
    assert!(capture(&mut host)?.card == card);
    Ok(())
}

/// Set PSX_CHD and PSX_BIOS to absolute paths and run cargo test --release -p retroflux-psx-libretro -- --ignored
#[test]
#[ignore = "requires a local US CHD and pinned scph5501.bin"]
fn cross_restore_at_load_and_bios_mode_change() -> Result<(), CoreError> {
    let path = PathBuf::from(std::env::var_os("PSX_CHD").ok_or("set PSX_CHD")?).canonicalize()?;
    let firmware =
        PathBuf::from(std::env::var_os("PSX_BIOS").ok_or("set PSX_BIOS")?).canonicalize()?;
    assert_eq!(firmware.file_name().unwrap(), BIOS_NAME);
    let bios = std::fs::read(&firmware)?;
    let dir = CString::new(firmware.parent().unwrap().to_str().unwrap())?;
    DIRECTORY.set(dir.as_ptr());
    // SAFETY: one test owns the export on this thread; callbacks and directory
    // remain live through deinit and never reenter the core.
    unsafe {
        retro_set_environment(Some(environment));
        retro_set_video_refresh(Some(video));
        retro_set_audio_sample_batch(Some(audio));
        retro_set_input_poll(Some(poll));
        retro_set_input_state(Some(input));
        retro_init();
    }
    let mut host = load(&path, &bios)?;
    let initial = capture(&mut host)?;
    let early = [step(&mut host, 1)?, step(&mut host, 2)?];
    let [mut prior, mut before] = [step(&mut host, 3)?, step(&mut host, 4)?];
    for frame in 5..=300 {
        let during = step(&mut host, frame)?;
        if during.av == before.av {
            prior = before;
            before = during;
            continue;
        }
        eprintln!(
            "BIOS mode change at frame {frame}: {:?} -> {:?}",
            before.av, during.av
        );
        let future = [
            before,
            during,
            step(&mut host, frame + 1)?,
            step(&mut host, frame + 2)?,
        ];
        // First force a presentation in the old mode after discarding the new one,
        // then restore immediately before and on the transition itself.
        replay(&mut host, frame - 2, &prior, &future)?;
        replay(&mut host, frame - 1, &future[0], &future[1..])?;
        replay(&mut host, frame, &future[1], &future[2..])?;

        let mut dirty = initial.card.clone();
        dirty[8192] ^= 1;
        set_card(&mut host, &dirty)?;
        host.reset()?;
        // SAFETY: both sessions remain loaded on the owner thread.
        unsafe { retro_reset() };
        let reset = capture(&mut host)?;
        assert!(reset.card == dirty);
        let restarted = step(&mut host, 1)?;
        assert!(restarted.card == dirty);
        assert!(restarted.output == early[0].output);
        assert!(restarted.native == early[0].native);
        // SAFETY: no borrowed memory or pending callbacks survive unload.
        unsafe { retro_unload_game() };
        let mut fresh_host = load(&path, &bios)?;
        let fresh = capture(&mut fresh_host)?;
        assert!(fresh.native == initial.native && fresh.card == initial.card);
        replay(&mut fresh_host, frame, &future[1], &future[2..])?;
        replay(&mut fresh_host, 0, &initial, &early)?;
        // SAFETY: all snapshots are owned; the first game is no longer running.
        unsafe { retro_unload_game() };
        controllers::check(&path, &bios)?;
        enhanced::check(&path, &bios)?;
        drive_controls(&path, &bios, false)?;
        let playlist = std::env::var_os("PSX_M3U").map(PathBuf::from);
        if let Some(path) = playlist.as_deref() {
            drive_controls(path, &bios, true)?;
        }
        if let Some(recording) = std::env::var_os("PSX_HANDOFF_RECORDING") {
            let list = playlist.as_deref().ok_or("set PSX_M3U for the handoff")?;
            let open = std::env::var("PSX_OPEN_AFTER")?.parse()?;
            let mut game = load(list, &bios)?;
            let _loaded = LoadedDrive;
            recorded_branches(&mut game, list, Path::new(&recording), Some(open))?;
        }
        if let Some(recording) = std::env::var_os("PSX_RECORDING") {
            let mut gameplay = load(&path, &bios)?;
            recorded_branches(&mut gameplay, &path, Path::new(&recording), None)?;
            // SAFETY: no borrowed export state survives the replay.
            unsafe { retro_unload_game() };
        }
        // A foreign disc must be rejected atomically on both adapters.
        if let Some(other) = std::env::var_os("PSX_OTHER_CHD") {
            let mut second = load(Path::new(&other), &bios)?;
            let cold = capture(&mut second)?;
            assert!(cold.card == initial.card);
            let before = step(&mut second, 1)?;
            let control = step(&mut second, 2)?;
            replay(&mut second, 1, &before, &[])?;
            let error = second.restore_state(&initial.export).unwrap_err();
            assert!(error.to_string().contains("wrong BIOS or disc"), "{error}");
            // SAFETY: valid storage from the other title, not aliased with the export.
            unsafe {
                assert!(!retro_unserialize(
                    initial.native.as_ptr().cast(),
                    initial.native.len()
                ));
            }
            let rejected = capture(&mut second)?;
            assert!(rejected.native == before.native && rejected.card == before.card);
            let continued = step(&mut second, 2)?;
            assert!(continued.output == control.output && continued.av == control.av);
            assert!(continued.native == control.native && continued.card == control.card);
            assert!(host.capture_state()? == restarted.native);
            assert!(host.save_ram()? == dirty);
            // SAFETY: the second title has finished and the snapshots are owned.
            unsafe { retro_unload_game() };
        }
        // SAFETY: final owner-thread teardown, all output copied.
        unsafe { retro_deinit() };
        return Ok(());
    }
    Err("no BIOS display mode change within 300 frames".into())
}
