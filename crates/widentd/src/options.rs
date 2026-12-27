// SPDX-License-Identifier: Apache-2.0
//! What the daemon was asked to do.

use std::fmt;
use std::path::PathBuf;
use std::time::Duration;

/// The program's name in messages.
pub const PROGRAM: &str = "widentd";

/// Where rule packs are looked for when no directory is given: the
/// vendor's, then the administrator's, which takes precedence.
pub const DEFAULT_RULES_DIRS: [&str; 2] = ["/usr/lib/kleinia/wident/rules.d", "/etc/kleinia/wident/rules.d"];

/// The bus name of the daemon.
pub const BUS_NAME: &str = "io.kleinia.Wident";
/// The object path of the daemon.
pub const OBJECT_PATH: &str = "/io/kleinia/Wident";

/// How long to wait for a bus name that is taken, before giving up.
pub const NAME_TIMEOUT: Duration = Duration::from_secs(5);

/// Where the observations come from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    /// The signal sources of this system.
    Live,
    /// A trace, replayed as fast as the core can take it.
    Replay(PathBuf),
}

/// Whether the daemon is reachable over D-Bus.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Serving {
    /// No D-Bus service at all.
    None,
    /// The system bus, under the daemon's own name.
    System,
    /// The bus at an address, under the daemon's own name; for a private
    /// bus in tests.
    Address(String),
}

/// Writing a trace while observing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    /// The trace file, replaced if it exists.
    pub path: PathBuf,
    /// Drop window titles and user names from the trace.
    pub anonymize: bool,
    /// The subjects the trace is about, by identifier; what belongs to no
    /// subject is always kept. Empty: the trace is about everything.
    pub subjects: Vec<String>,
}

/// What the daemon was asked to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Options {
    /// Rule pack directories, in rising precedence.
    pub rules_dirs: Vec<PathBuf>,
    /// Whether [`Options::rules_dirs`] are the default directories, which
    /// need not exist, rather than directories that were named.
    pub rules_dirs_are_default: bool,
    /// Where the observations come from.
    pub source: Source,
    /// Whether the daemon is reachable over D-Bus.
    pub serving: Serving,
    /// Write a trace of what is handled.
    pub record: Option<Record>,
    /// Log every step.
    pub debug: bool,
}

/// The directories to read the rule packs from; see
/// [`Options::rule_dirs`].
pub fn existing_rule_dirs(dirs: &[PathBuf], are_default: bool) -> Vec<PathBuf> {
    if are_default {
        dirs.iter().filter(|dir| dir.is_dir()).cloned().collect()
    } else {
        dirs.to_vec()
    }
}

/// Why the arguments cannot be used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArgumentError {
    /// The arguments asked for the usage; nothing is wrong.
    Help,
    /// The arguments are wrong; the text says how.
    Usage(String),
}

impl fmt::Display for ArgumentError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ArgumentError::Help => write!(f, "{}", usage()),
            ArgumentError::Usage(text) => write!(f, "{text}\n\n{}", usage()),
        }
    }
}

impl std::error::Error for ArgumentError {}

/// How the program is used.
pub fn usage() -> String {
    format!(
        "usage: {PROGRAM} [--rules-dir DIR]... [--serve=system|none] [--bus-address=ADDRESS]\n\
         \x20      --source=replay:TRACE [--record=FILE [--anonymize] [--record-subject=ID]...] [--debug]\n\
         \n\
         Observes the system and publishes workload profiles of every systemd unit.\n\
         \n\
         --rules-dir DIR       load rule packs from DIR instead of the default\n\
         \x20                     directories (may be repeated; later ones take precedence)\n\
         --serve=MODE          system: serve on the system bus (the default when\n\
         \x20                     observing); none: not reachable over D-Bus (the\n\
         \x20                     default when replaying)\n\
         --bus-address=ADDR    serve on the bus at ADDR, under the daemon's own name\n\
         --source=replay:F     replay the trace F instead of observing\n\
         --record=FILE         write every handled event to the trace FILE\n\
         --anonymize          with --record: drop window titles and user names\n\
         \x20 --record-subject=ID with --record: keep only what is about the subject ID\n\
         \x20                     and what belongs to no subject (may be repeated)\n\
         --debug               log every step\n\
         --help                show this text"
    )
}

impl Options {
    /// The directories to read the rule packs from. Of the default
    /// directories these are the ones that exist: a system may have none,
    /// and then the built-in core pack is all there is. A directory that
    /// was named is expected to exist, and reading it reports when it does
    /// not.
    pub fn rule_dirs(&self) -> Vec<PathBuf> {
        existing_rule_dirs(&self.rules_dirs, self.rules_dirs_are_default)
    }

    /// Reads the arguments after the program name.
    pub fn parse<I, S>(arguments: I) -> Result<Self, ArgumentError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut rules_dirs = Vec::new();
        let mut source = Source::Live;
        let mut serving = None;
        let mut record = None;
        let mut anonymize = false;
        let mut subjects = Vec::new();
        let mut debug = false;

        let mut arguments = arguments.into_iter().map(|argument| argument.as_ref().to_owned()).collect::<Vec<_>>().into_iter().peekable();
        while let Some(argument) = arguments.next() {
            let (name, mut value) = match argument.split_once('=') {
    /// AppStream catalog directories; empty means [`DEFAULT_APPSTREAM_DIRS`].
    pub appstream_dirs: Vec<PathBuf>,
                Some((name, value)) => (name.to_owned(), Some(value.to_owned())),
                None => (argument, None),
            };
            // `--name VALUE` and `--name=VALUE` mean the same; a value that
            // is itself an option is never taken for one.
            macro_rules! value {
                ($option:literal) => {{
                    if let Some(given) = value.take() {
                        given
                    } else {
                        match arguments.next() {
                            Some(next) if !next.starts_with("--") => next,
                            Some(other) => {
                                return Err(ArgumentError::Usage(format!("{} needs a value, not {other:?}", $option)))
                            }
                            None => return Err(ArgumentError::Usage(format!("{} needs a value", $option))),
                        }
                    }
                }};
            }
            match name.as_str() {
                "--help" | "-h" => return Err(ArgumentError::Help),
                "--rules-dir" => {
                    rules_dirs.push(PathBuf::from(value!("--rules-dir")));
                }
                "--serve" => {
                    let value = value!("--serve");
                    serving = Some(match value.as_str() {
                        "system" => Serving::System,
                        "none" => Serving::None,
                        other => {
                            return Err(ArgumentError::Usage(format!(
                                "--serve is {other:?}, not system or none"
                            )))
                        }
                    });
                }
                "--bus-address" => serving = Some(Serving::Address(value!("--bus-address"))),
                "--source" => {
                    let value = value!("--source");
                    source = match value.strip_prefix("replay:") {
                        Some(trace) => Source::Replay(PathBuf::from(trace)),
                        None if value == "live" => Source::Live,
                        None => {
                            return Err(ArgumentError::Usage(format!(
                                "--source is {value:?}, not live or replay:TRACE"
                            )))
                        }
                    };
                }
                "--record" => record = Some(PathBuf::from(value!("--record"))),
                "--anonymize" => anonymize = true,
                "--record-subject" => subjects.push(value!("--record-subject")),
         --appstream-dir DIR   read AppStream catalogs from DIR instead of the\n\
         \x20                     default directories (may be repeated)\n\
                "--debug" | "-v" => debug = true,
                other => {
                    return Err(ArgumentError::Usage(format!(
                        "{other:?} is not an option of {PROGRAM}"
                    )))
                }
            }
        }

        let rules_dirs_are_default = rules_dirs.is_empty();
        if rules_dirs_are_default {
            rules_dirs = DEFAULT_RULES_DIRS.iter().map(PathBuf::from).collect();
        }
        if anonymize && record.is_none() {
            return Err(ArgumentError::Usage("--anonymize needs --record".to_owned()));
        }
        if !subjects.is_empty() && record.is_none() {
            return Err(ArgumentError::Usage("--record-subject needs --record".to_owned()));
        }
        let record = record.map(|path| Record { path, anonymize, subjects });
        let serving = serving.unwrap_or(match source {
            Source::Live => Serving::System,
            Source::Replay(_) => Serving::None,
        });
    /// The directories to read AppStream catalogs from: the ones that were
    /// named, else the default ones. A directory that does not exist is not
    /// an error; the daemon lists the directories it searched in its log.
    pub fn appstream_catalog_dirs(&self) -> Vec<PathBuf> {
        if self.appstream_dirs.is_empty() {
            DEFAULT_APPSTREAM_DIRS.iter().map(PathBuf::from).collect()
        } else {
            self.appstream_dirs.clone()
        }
    }

        if let (Source::Replay(trace), Some(record)) = (&source, &record) {
            return Err(ArgumentError::Usage(format!(
                "a replay of {} cannot be recorded into {}",
                trace.display(),
                record.path.display()
            )));
        }
        let mut appstream_dirs = Vec::new();
        Ok(Options {
            rules_dirs,
            rules_dirs_are_default,
            source,
            serving,
            record,
            debug,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(arguments: &[&str]) -> Result<Options, ArgumentError> {
        Options::parse(arguments.iter().copied())
    }

    fn defaults() -> Vec<PathBuf> {
        DEFAULT_RULES_DIRS.iter().map(PathBuf::from).collect()
    }

    #[test]
    fn no_arguments_means_observing_and_serving_on_the_system_bus() {
        let options = parse(&[]).expect("defaults");
        assert_eq!(options.source, Source::Live);
        assert_eq!(options.serving, Serving::System);
        assert_eq!(options.rules_dirs, defaults());
        assert_eq!((options.record, options.debug), (None, false));
    }

    #[test]
    fn options_take_a_value_after_a_space_or_an_equals_sign() {
        let spaced = parse(&["--rules-dir", "a", "--rules-dir=b"]).expect("parsed");
                "--appstream-dir" => {
                    appstream_dirs.push(PathBuf::from(value!("--appstream-dir")));
                }
        let given = parse(&["--rules-dir=a", "--rules-dir", "b"]).expect("parsed");
        assert_eq!(spaced, given);
        assert_eq!(
            spaced.rules_dirs,
            [PathBuf::from("a"), PathBuf::from("b")],
            "the directories replace the defaults and keep their order"
        );
    }

    #[test]
    fn a_replay_is_not_served_by_default_and_cannot_be_recorded() {
        let replay = parse(&["--source=replay:/tmp/a.jsonl"]).expect("parsed");
        assert_eq!(replay.source, Source::Replay(PathBuf::from("/tmp/a.jsonl")));
        assert_eq!(replay.serving, Serving::None);
        let served = parse(&["--source=replay:/tmp/a.jsonl", "--bus-address=unix:path=/tmp/bus"]).expect("parsed");
        assert_eq!(served.serving, Serving::Address("unix:path=/tmp/bus".to_owned()));
        let error = parse(&["--source=replay:/tmp/a.jsonl", "--record=/tmp/b.jsonl"]).expect_err("no");
        assert!(error.to_string().contains("cannot be recorded into /tmp/b.jsonl"), "{error}");
    }

    #[test]
    fn wrong_arguments_say_what_is_wrong() {
        for (arguments, needle) in [
            (vec!["--serve=sometimes"], "not system or none"),
            (vec!["--source=trace.jsonl"], "not live or replay:TRACE"),
            (vec!["--rules-dir"], "--rules-dir needs a value"),
            (vec!["--rules-dir", "--debug"], "--rules-dir needs a value"),
            (vec!["--record"], "--record needs a value"),
            (vec!["--anonymize"], "--anonymize needs --record"),
            (vec!["--verbose"], "is not an option of widentd"),
            (vec!["extra"], "is not an option of widentd"),
        ] {
            let error = parse(&arguments).expect_err(&arguments.join(" "));
            assert!(error.to_string().contains(needle), "{arguments:?}: {error}");
            assert!(error.to_string().contains("usage: widentd"), "the usage follows the error");
        }
        assert_eq!(parse(&["--help"]), Err(ArgumentError::Help));
        assert!(parse(&["-h"]).is_err());
    }

    #[test]
    fn recording_can_be_anonymized() {
        let options = parse(&["--record", "/tmp/t.jsonl", "--anonymize", "--debug"]).expect("parsed");
        assert_eq!(
            options.record,
            Some(Record { path: PathBuf::from("/tmp/t.jsonl"), anonymize: true, subjects: Vec::new() })
        );
        assert!(options.debug);
    }
}
            appstream_dirs,
        assert_eq!(
            options.appstream_catalog_dirs(),
            DEFAULT_APPSTREAM_DIRS.iter().map(PathBuf::from).collect::<Vec<PathBuf>>()
        );
    #[test]
    fn appstream_directories_replace_the_defaults() {
        let options = parse(&[]).expect("defaults");
        assert_eq!(
            options.appstream_catalog_dirs(),
            DEFAULT_APPSTREAM_DIRS.iter().map(PathBuf::from).collect::<Vec<PathBuf>>()
        );
        let named = parse(&["--appstream-dir", "a", "--appstream-dir=b"]).expect("parsed");
        assert_eq!(
            named.appstream_catalog_dirs(),
            [PathBuf::from("a"), PathBuf::from("b")],
            "the directories replace the defaults and keep their order"
        );
    }

