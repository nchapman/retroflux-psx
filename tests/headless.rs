use native_retroflux_psx::{Core, REVERSE};
use retroflux_sdk::Content;
use retroflux_test_host::TestHost;

#[test]
fn input_and_reset_drive_the_bar_at_sixty_hertz() {
    let mut host = TestHost::<Core>::load(Content::None).unwrap();
    host.input.push([((0, REVERSE), 1)].into());
    host.run_frames(2).unwrap();
    let frame = host.video.last_frame().unwrap();
    assert_eq!((frame.width, frame.height), (16, 8));
    assert_eq!(&frame.data[30..32], &0x07e0_u16.to_ne_bytes());
    host.reset().unwrap();
    host.run_frames(1).unwrap();
    let frame = host.video.last_frame().unwrap();
    assert_eq!(&frame.data[..2], &0x07e0_u16.to_ne_bytes());
    host.run_frames(57).unwrap();
    assert_eq!(host.video.presentations(), 60);
    assert_eq!(host.audio.samples().len(), 48_000);
}

#[test]
fn checkpoint_replays_the_same_column_and_rejects_invalid_positions() {
    let mut host = TestHost::<Core>::load(Content::None).unwrap();
    host.run_frames(3).unwrap();
    let checkpoint = host.capture_state().unwrap();
    assert_eq!(checkpoint, [3]);
    host.run_frames(1).unwrap();
    let expected = host.video.last_frame().unwrap().data.to_vec();
    host.restore_state(&checkpoint).unwrap();
    host.run_frames(1).unwrap();
    assert_eq!(host.video.last_frame().unwrap().data, expected);
    assert!(host.restore_state(&[16]).is_err());
}

#[cfg(feature = "profile")]
#[test]
fn profile_counts_reverse_steps_and_drains_to_zero() {
    use native_retroflux_psx::profile;

    let mut host = TestHost::<Core>::load_counting(Content::None).unwrap();
    profile::take();
    host.input.push([((0, REVERSE), 1)].into());
    host.run_frames(2).unwrap();
    let counts = profile::take();
    assert_eq!(counts[0], ("dist.bar.direction.forward", 1));
    assert_eq!(counts[1], ("dist.bar.direction.reverse", 1));
    assert!(profile::take().iter().all(|(_, count)| *count == 0));
}

#[cfg(feature = "diagnostics")]
#[test]
fn observed_step_reports_the_display_store_without_changing_output() {
    use retroflux_core::Host;
    use retroflux_sdk::{Location, NativeSession};
    use retroflux_trace::watch::Watch;

    let mut observed = NativeSession::<Core>::load(Content::None).unwrap();
    let mut sinks = TestHost::<Core>::load(Content::None).unwrap();
    let mut watch = Watch::new(Location {
        region: "display",
        offset: 0,
    });
    let mut host = Host {
        input: &mut sinks.input,
        video: &mut sinks.video,
        audio: &mut sinks.audio,
        av: &mut sinks.av,
    };
    observed.step_observed(&mut host, &mut watch).unwrap();
    let store = watch.last_change().unwrap();
    assert_eq!((store.frame, store.before, store.after), (1, 0, 1));
    let pixels = sinks.video.last_frame().unwrap().data.to_vec();
    sinks.run_frames(1).unwrap();
    assert_eq!(sinks.video.last_frame().unwrap().data, pixels);
}

#[test]
fn synthetic_core_rejects_files() {
    assert!(TestHost::<Core>::load(Content::Bytes(&[0])).is_err());
}
