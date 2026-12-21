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

#[test]
fn sampling_leaves_start_signal_unread_and_rejects_multiple_cases() {
    let options = parse("--mode sample").unwrap();
    let mut data = json!({"project":env!("CARGO_PKG_NAME"), "cases":[{"frames":5}]});
    let bytes = format!("{data}\n\n");
    let mut input = bytes.as_bytes();
    assert_eq!(selection(&mut input, &options).unwrap(), data);
    assert_eq!(input, b"\n");
    data["cases"]
        .as_array_mut()
        .unwrap()
        .push(json!({"frames":3}));
    assert!(selection(&mut format!("{data}\n").as_bytes(), &options).is_err());
    assert!(selection(&mut data.to_string().as_bytes(), &options).is_err());
}
