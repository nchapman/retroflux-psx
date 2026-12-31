use native_retroflux_psx::{Core, bus::BIOS_NAME, media::ChdDisc, system::System};
use retroflux_sdk::{
    Button, Content, CoreError, Emulator, JoypadPort, Load, NativeSession, Step, StereoSample,
};
use retroflux_test_host::{
    PixelFormat, TestHost,
    conformance::{Channel, Checks, Frame},
};
use std::path::{Path, PathBuf};

#[test]
fn requires_a_full_path_disc() {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    assert_eq!(Core::INFO.extensions, ["chd", "cue", "bin", "m3u"]);
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    assert_eq!(Core::INFO.extensions, ["chd", "bin"]);
    const { assert!(Core::NEED_FULLPATH && !Core::INFO.supports_no_content) };
    for content in [Content::None, Content::Bytes(b"MComprHD")] {
        let error = NativeSession::<Core>::load(content)
            .err()
            .unwrap()
            .to_string();
        for hint in ["full-path", ".bin", ".chd", BIOS_NAME, "512 KiB"] {
            assert!(error.contains(hint), "{error}");
        }
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        assert!(error.contains(".cue") && error.contains(".m3u"), "{error}");
    }
}

/// With analog sticks, the export offers no controllers unless they are declared.
#[test]
fn frontends_can_choose_a_controller_for_both_sockets() {
    assert!(matches!(
        Core::JOYPAD_PORTS,
        [JoypadPort::Pad(_), JoypadPort::Pad(_)]
    ));
}

#[test]
fn firmware_is_checked_before_opening_the_disc() {
    let disc = Path::new("absent.chd");
    let bad = vec![0; 512 * 1024];
    for (files, reason) in [
        (vec![], "missing required firmware"),
        (
            vec![("scph5500.bin", bad.as_slice())],
            "undeclared firmware",
        ),
        (vec![(BIOS_NAME, &bad[1..])], "expected 524288 bytes"),
        (vec![(BIOS_NAME, bad.as_slice())], "BLAKE3 mismatch"),
    ] {
        let error = NativeSession::<Core>::load(Load::path(disc).firmware(&files))
            .err()
            .unwrap();
        assert!(error.to_string().contains(reason), "{error}");
    }
}

/// PSX_CHD=/absolute/game.chd PSX_BIOS=firmware/scph5501.bin cargo test --release --test headless -- --ignored
#[test]
#[ignore = "requires a local US CHD and the pinned scph5501.bin"]
fn bios_boot_delivers_console_outputs_and_preserves_restored_card() -> Result<(), CoreError> {
    let path = PathBuf::from(std::env::var_os("PSX_CHD").ok_or("set PSX_CHD")?).canonicalize()?;
    let firmware = PathBuf::from(std::env::var_os("PSX_BIOS").ok_or("set PSX_BIOS")?);
    let bios = std::fs::read(&firmware)?;
    let name = firmware
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or("invalid firmware filename")?;
    let files = [(name, bios.as_slice())];
    let load = Load::path(&path).firmware(&files);
    let session = NativeSession::<Core>::load(load)?;
    let av = session.av_info();
    assert_eq!((av.geometry.width, av.geometry.height), (320, 240));
    assert_eq!(
        av.geometry.aspect_ratio.map(f32::to_bits),
        Some(0x3f9c_09c1)
    );
    assert_eq!((av.frames_per_second, av.sample_rate_hz), (59.94, 44100.0));
    // The game may have patches, which keep some more.
    assert!(session.state_bytes() >= System::STATE_BYTES);
    assert_eq!(session.system_ram().len(), 2 * 1024 * 1024);
    let mut host = TestHost::recording(session);
    let mut card = host.save_ram()?;
    assert_eq!(card.len(), 128 * 1024);
    assert_eq!(&card[..2], b"MC");
    card[8192] ^= 1;
    host.restore_save_ram(&card)?;
    let mut system = System::load(name, &bios, ChdDisc::open(&path)?)?;
    system.card_mut().copy_from_slice(&card);
    host.input.push(
        [
            ((0, Button::Start.control()), 1),
            ((0, Button::B.control()), 1),
        ]
        .into(),
    );
    for pad in [0x4008, 0, 0] {
        let start = host.audio.samples().len();
        system.run_frame(pad)?;
        assert_eq!(host.run_frames(1)?, Step::Continue);
        assert_video(&mut host, &system);
        assert!(!system.audio().is_empty());
        assert_eq!(
            StereoSample::as_pairs(&host.audio.samples()[start..]),
            system.audio()
        );
        assert!(host.session().system_ram() == system.ram());
        assert!(host.save_ram()? == system.card());
    }
    assert!(host.session().system_ram().iter().any(|&b| b != 0));
    #[cfg(feature = "profile")]
    {
        use native_retroflux_psx::profile;
        let counts = profile::take();
        assert_eq!(counts[0].1, 3);
        assert_eq!(counts[1].1, system.cpu().cycles());
        assert_eq!(counts[2].1, host.audio.samples().len() as u64);
        assert!(profile::take().iter().all(|&(_, n)| n == 0));
    }
    let branch = host.capture_state()?;
    let ptr = host.session().system_ram().as_ptr();
    host.run_frames(2)?;
    let expected = host.capture_state()?;
    card[8192] ^= 1;
    host.restore_save_ram(&card)?;
    host.restore_state(&branch)?;
    assert_eq!(ptr, host.session().system_ram().as_ptr());
    assert!(host.save_ram()? == card);
    host.run_frames(2)?;
    assert!(host.capture_state()? == expected);
    assert!(host.save_ram()? == card);
    host.reset()?;
    assert!(host.session().system_ram().iter().all(|&b| b == 0));
    host.run_frames(1)?;
    assert!(host.save_ram()? == card);
    Checks::<Core>::new(load, &[Frame::default(); 3])
        .memory(&[Channel::System, Channel::Save])
        .with_state()
        .cold()
}

fn assert_video(host: &mut TestHost<Core>, system: &System) {
    let geometry = host.session().av_info().geometry;
    let frame = host.video.last_frame().unwrap();
    let (pixels, w, h) = system.frame();
    assert_eq!(
        (frame.width, frame.height),
        (geometry.width, geometry.height)
    );
    assert_eq!((frame.width as usize, frame.height as usize), (w, h));
    assert_eq!(frame.format, PixelFormat::Xrgb8888);
    assert_eq!(frame.pitch, w * 4);
    assert!(
        frame
            .data
            .iter()
            .copied()
            .eq(pixels.iter().flat_map(|p| p.to_ne_bytes()))
    );
}

#[test]
fn bios_errors_identify_the_required_dump() {
    for (bytes, reason) in [(vec![0; 10], "512 KiB"), (vec![0; 524288], "BLAKE3")] {
        let error = System::power(BIOS_NAME, &bytes).err().unwrap();
        assert!(
            error.contains(BIOS_NAME) && error.contains(reason),
            "{error}"
        );
    }
}

#[test]
fn disc_commands_are_the_only_live_option() {
    let live: Vec<_> = Core::OPTIONS
        .iter()
        .filter(|o| !o.startup_only)
        .map(|o| o.key)
        .collect();
    assert_eq!(live, ["retroflux_psx_disc"]);
}

#[test]
fn second_socket_devices_are_independent_startup_opt_ins() {
    for (key, default, values) in [
        (
            "retroflux_psx_pad1",
            "digital",
            &["digital", "dualshock"][..],
        ),
        (
            "retroflux_psx_pad2",
            "disabled",
            &["disabled", "enabled", "dualshock"],
        ),
        ("retroflux_psx_card2", "disabled", &["disabled", "enabled"]),
    ] {
        let option = Core::OPTIONS.iter().find(|opt| opt.key == key).unwrap();
        assert!(option.startup_only);
        assert_eq!(option.default, default);
        assert_eq!(option.values, values);
    }
    assert_eq!(Core::SAVE_RAM_BYTES, 131072);
}
