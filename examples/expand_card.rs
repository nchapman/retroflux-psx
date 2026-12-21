//! Copy a raw slot-one save and append a newly formatted second slot.
use native_retroflux_psx::frontio::{CARD_SIZE, FrontIo};
use std::io::{self, Read, Write};
use std::path::Path;

fn expand(source: &Path, destination: &Path) -> io::Result<()> {
    let mut input = std::fs::File::open(source)?;
    if !input.metadata()?.is_file() || input.metadata()?.len() != CARD_SIZE as u64 {
        return Err(io::Error::other("expected a raw 131072-byte save"));
    }
    let mut card = vec![0; CARD_SIZE];
    input.read_exact(&mut card)?;
    let mut output =
        tempfile::NamedTempFile::new_in(destination.parent().unwrap_or(Path::new(".")))?;
    output.write_all(&card)?;
    output.write_all(FrontIo::default().card())?;
    output.as_file().sync_all()?;
    output.persist_noclobber(destination)?;
    Ok(())
}

fn main() -> io::Result<()> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let [source, destination] = args.as_slice() else {
        return Err(io::Error::other(
            "usage: expand_card INPUT_128K NEW_OUTPUT_256K",
        ));
    };
    expand(source.as_ref(), destination.as_ref())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn preserves_original_and_never_overwrites_or_pads_invalid_input() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let input = dir.path().join("one.srm");
        let output = dir.path().join("two.srm");
        for size in [CARD_SIZE - 1, CARD_SIZE + 1] {
            fs::write(&input, vec![1; size])?;
            assert!(expand(&input, &output).is_err());
            assert!(!output.exists());
        }
        let original = vec![0xa5; CARD_SIZE];
        fs::write(&input, &original)?;
        assert!(expand(&input, &input).is_err());
        expand(&input, &output)?;
        assert_eq!(fs::read(&input)?, original);
        let pair = fs::read(&output)?;
        assert_eq!(pair[..CARD_SIZE], original);
        assert_eq!(&pair[CARD_SIZE..], FrontIo::default().card());
        fs::write(&output, b"occupied")?;
        assert!(expand(&input, &output).is_err());
        assert_eq!(fs::read(&output)?, b"occupied");
        Ok(())
    }
}
