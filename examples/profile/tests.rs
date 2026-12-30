use super::*;

fn parse(args: &str) -> Result<Options, CoreError> {
    Options::parse(args.split_whitespace().map(String::from))
}

#[test]
fn windows_are_one_based_and_never_truncated() {
    let options = parse("--mode time --first 3 --frames 2").unwrap();
    assert_eq!(options.window(4).unwrap(), 2..4);
    assert!(options.window(3).is_err());
    assert!(parse("--mode time --repeat 2").is_err());
    assert!(parse("--mode time --first 0").is_err());
    assert!(parse("--mode time --frames 1 --frames 1").is_err());
    assert_eq!(
        parse("--mode instrument").is_ok(),
        cfg!(feature = "profile")
    );
}

fn workload_data() -> Value {
    json!({
        "schema":"retroflux.workload.v2", "project":env!("CARGO_PKG_NAME"),
        "cases":[{
            "suite":"ntsc", "id":"probe", "group":"acceptance", "mode":"ntsc",
            "candidate_options":["retroflux_psx_cpu=interpreter"], "reference_options":{},
            "frames":5, "encoding":"raw", "recording":"/private/input",
            "content":"/private/disc.chd", "zip_member":null,
            "content_id":"a".repeat(64), "recording_checksum":"b".repeat(64),
            "native":{"kind":"chd", "single_pad":true, "firmware":[{
                "name":"scph5501.bin", "path":"/private/bios",
                "pin":{"size":524288, "blake3":"c".repeat(64)}
            }]}
        }]
    })
}

#[test]
fn sampling_leaves_start_signal_unread_and_rejects_multiple_cases() {
    let options = parse("--mode sample").unwrap();
    let mut data = workload_data();
    let bytes = format!("{data}\n\n");
    let mut input = bytes.as_bytes();
    assert_eq!(selection(&mut input, &options).unwrap()[0].id, "probe");
    assert_eq!(input, b"\n");
    assert!(selection(&mut data.to_string().as_bytes(), &options).is_err());
    let mut second = data["cases"][0].clone();
    second["id"] = "second".into();
    data["cases"].as_array_mut().unwrap().push(second);
    assert!(selection(&mut format!("{data}\n").as_bytes(), &options).is_err());
    let timing = parse("--mode time").unwrap();
    assert!(selection(&mut format!("{data}\n").as_bytes(), &timing).is_ok());
    data["cases"][1]["frames"] = 500_000.into();
    assert!(selection(&mut format!("{data}\n").as_bytes(), &timing).is_err());
}

#[test]
fn workload_rejects_unsupported_modes_options_and_windows() {
    let timing = parse("--mode time --frames 5").unwrap();
    for (key, value) in [
        ("candidate_options", json!([])),
        ("candidate_options", json!(["retroflux_psx_cpu=other"])),
        ("mode", json!("dualshock")),
        ("group", json!("compatibility")),
        ("frames", json!(4)),
    ] {
        let mut data = workload_data();
        data["cases"][0][key] = value;
        assert!(selection(&mut format!("{data}\n").as_bytes(), &timing).is_err());
    }
}

#[test]
fn nothing_passes_for_a_renderer_or_scale_that_it_is_not() {
    assert!(require_choices(true, true, None).is_ok());
    assert!(require_choices(false, false, None).is_ok());
    assert!(require_choices(true, false, None).is_err());
    for (asked, opened) in [(true, true), (true, false), (false, false)] {
        let e = require_choices(asked, opened, Some("drawing at 4x")).unwrap_err();
        assert!(e.to_string().contains("4x"));
    }
}

#[test]
fn the_gpu_is_never_its_own_baseline() {
    assert!(parity::require_software(false).is_ok());
    let e = parity::require_software(true).unwrap_err();
    assert!(e.to_string().contains("retroflux_psx_renderer=software"));
}

#[test]
fn messages_to_the_player_are_heard_beside_other_sinks() {
    let mut av = LatestAv::default();
    let mut listener = Listener {
        av: &mut av,
        heard: None,
    };
    assert!(listener.message("drawing in software", 60));
    assert_eq!(listener.heard.as_deref(), Some("drawing in software"));
}
