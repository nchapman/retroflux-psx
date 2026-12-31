//! Compatibility option for hosts without standard disc controls.
//! Treat it as a command, never as the source of truth about mounted media.
use super::{Core, CoreError, System};

#[derive(Clone, Copy, PartialEq)]
enum Command {
    Status,
    Open,
    Empty,
    Insert(u8),
}

impl Command {
    fn parse(value: &str) -> Result<Self, CoreError> {
        match value {
            "status" => Ok(Self::Status),
            "open" => Ok(Self::Open),
            "empty" => Ok(Self::Empty),
            _ => match value.parse() {
                Ok(number @ 1..=8) => Ok(Self::Insert(number)),
                _ => Err("expected status, open, empty or disc number 1 to 8".into()),
            },
        }
    }

    fn actual(system: &System) -> Self {
        if system.tray_open() {
            Self::Open
        } else if system.empty_tray() {
            Self::Empty
        } else {
            Self::Insert(system.disc_number())
        }
    }

    fn status(self) -> String {
        match self {
            Self::Open => "Disc tray open.".into(),
            Self::Empty => "Disc tray closed and empty.".into(),
            Self::Insert(number) => format!("Disc {number} inserted."),
            Self::Status => unreachable!("status is not a drive state"),
        }
    }

    fn apply(self, system: &mut System) -> Result<(), &'static str> {
        match self {
            Self::Open => system.change_disc(None),
            Self::Empty => system.change_disc(Some(0)),
            Self::Insert(number) => system.change_disc(Some(number)),
            Self::Status => Ok(()),
        }
    }
}

pub(super) struct Menu {
    last: Command,
    stale: bool,
    pub(super) notice: Option<String>,
}

impl Menu {
    pub(super) fn boot(system: &mut System, value: &str) -> Result<Self, CoreError> {
        let last = Command::parse(value)?;
        let mut notice = None;
        match last {
            Command::Insert(number) => {
                system.boot_disc(number);
                if system.disc_number() != number {
                    notice = Some("Disc unavailable. Starting with disc 1.".into());
                }
            }
            Command::Status => notice = Some(Command::actual(system).status()),
            Command::Open => last.apply(system)?,
            Command::Empty => {
                system.change_disc(None)?;
                last.apply(system)?;
            }
        }
        Ok(Self {
            last,
            stale: false,
            notice,
        })
    }

    pub(super) fn drive_changed(&mut self) {
        self.notice = None;
        self.stale = self.last != Command::Status;
    }

    pub(super) fn restored(&mut self, system: &System) {
        let actual = Command::actual(system);
        self.notice = (actual != self.last).then(|| actual.status());
        // Allow status queries and invalid indices to be retried. Ignore
        // stale drive commands so they cannot displace the restore notice.
        self.stale = actual != self.last
            && match self.last {
                Command::Status => false,
                Command::Insert(n) => usize::from(n) <= system.disc_count(),
                Command::Open | Command::Empty => true,
            };
    }

    pub(super) fn select(&mut self, system: &mut System, value: &str) -> Result<(), CoreError> {
        let command = Command::parse(value)?;
        // Unrelated frontend updates resend the whole menu. Don't undo a
        // restore or SDK operation. Status re-arms the same command.
        if self.stale && self.last == command {
            return Ok(());
        }
        self.stale = false;
        self.last = command;
        // Invalid drive operations are recoverable; returning a core error
        // would terminate the session. A rejected command can be retried.
        self.notice = if command == Command::Status {
            Some(Command::actual(system).status())
        } else {
            command.apply(system).err().map(String::from)
        };
        Ok(())
    }
}

impl Core {
    /// True when the lid is open, as distinct from a closed, empty tray.
    pub fn tray_open(&self) -> bool {
        self.system.tray_open()
    }

    /// One-based image number, or `None` when no disc is inserted.
    pub fn inserted_disc(&self) -> Option<u8> {
        match Command::actual(&self.system) {
            Command::Insert(number) => Some(number),
            _ => None,
        }
    }
}
