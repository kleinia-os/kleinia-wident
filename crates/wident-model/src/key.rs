// SPDX-License-Identifier: Apache-2.0
//! Attribute names a rule condition may use, and the specificity order of
//! the identity ones.
//!
//! Every attribute is a set of strings: a single-valued attribute is a set
//! of at most one element, and an absent attribute is the empty set. The
//! levels (`none`, `single`, `active`, …) are computed by the core from the
//! sampled counters and the thresholds of the rule set, so a rule is a
//! declaration over facts and never carries a number of its own.

/// `X-Kleinia-Workload` of the subject's desktop entry: the application's
/// own statement of its scenario.
pub const WORKLOAD: &str = "workload";
/// `SteamAppId` from the environment of a task of the subject.
pub const STEAM_APPID: &str = "steam_appid";
/// `UMU_ID` from the environment of a task of the subject, or its `GAMEID`
/// when that one starts with `umu-`: the id the umu launcher gave the game.
pub const UMU_ID: &str = "umu_id";
/// `STORE` from the environment of a task of the subject: the store the umu
/// launcher took the game from.
pub const STORE: &str = "store";
/// `HEROIC_APP_NAME` from the environment of a task of the subject: the name
/// of the game the Heroic launcher started.
pub const HEROIC_APP_NAME: &str = "heroic_app_name";
/// `HEROIC_APP_SOURCE` from the environment of a task of the subject: the
/// store the Heroic launcher took the game from.
pub const HEROIC_APP_SOURCE: &str = "heroic_app_source";
/// `LUTRIS_GAME_UUID` from the environment of a task of the subject: the id
/// the Lutris launcher gave the game.
pub const LUTRIS_GAME_UUID: &str = "lutris_game_uuid";
/// `GAMEMODERUNEXEC` from the environment of a task of the subject: the
/// command GameMode was asked to run, present only for processes launched
/// through `gamemoderun`.
pub const GAMEMODE: &str = "gamemode";
/// Flatpak application id.
pub const FLATPAK_ID: &str = "flatpak_id";
/// Desktop-entry id without the `.desktop` suffix.
pub const DESKTOP_ID: &str = "desktop_id";
/// Unit name as systemd reports it, without the manager prefix.
pub const UNIT: &str = "unit";
/// Name of the RPM owning the subject's main executable.
pub const RPM: &str = "rpm";
/// Executable paths of the subject's tasks (`/proc/<pid>/exe`).
pub const EXE: &str = "exe";
/// Titles of the subject's windows. Used for matching only; never published.
pub const TITLE: &str = "title";
/// Process names (`comm`) of the subject's tasks.
pub const COMM: &str = "comm";
/// Command lines of the subject's tasks, arguments joined by spaces. Used
/// for matching only; never published and never recorded in a trace.
pub const CMDLINE: &str = "cmdline";
/// Cgroup path of the subject, as in `/proc/<pid>/cgroup`.
pub const CGROUP: &str = "cgroup";
/// Every `Categories` entry of the subject's desktop entry.
pub const DESKTOP_CATEGORY: &str = "desktop_category";
/// Agent class (`app` or `sys`) of a published agent a task belongs to.
pub const AGENT_CLASS: &str = "agent_class";
/// Launch class of the subject.
pub const LAUNCH: &str = "launch";

/// Identity keys, most specific first. A name rule's specificity is the
/// position of its most specific key; of two name rules that both match, the
/// one using the more specific key wins, and two that share a position are
/// reported as a conflict.
pub const IDENTITY: [&str; 20] = [
    WORKLOAD,
    STEAM_APPID,
    UMU_ID,
    STORE,
    HEROIC_APP_NAME,
    HEROIC_APP_SOURCE,
    LUTRIS_GAME_UUID,
    GAMEMODE,
    FLATPAK_ID,
    DESKTOP_ID,
    UNIT,
    RPM,
    EXE,
    TITLE,
    COMM,
    CMDLINE,
    CGROUP,
    DESKTOP_CATEGORY,
    AGENT_CLASS,
    LAUNCH,
];

/// `focused`, `visible` or `background`; absent when nothing is known.
pub const ATTENTION: &str = "attention";
/// `true` when a window of the subject covers the whole screen.
pub const FULLSCREEN: &str = "fullscreen";

/// `media.role` of every running audio stream of the subject.
pub const AUDIO_ROLE: &str = "audio.role";
/// `media.category` of every running audio stream of the subject.
pub const AUDIO_CATEGORY: &str = "audio.category";
/// `true` when a playback stream is running.
pub const AUDIO_PLAYBACK: &str = "audio.playback";
/// `true` when a live capture stream is running.
pub const AUDIO_CAPTURING: &str = "audio.capturing";

/// `idle`, `active` or `busy`, per GPU engine class: `active` from the
/// `gpu_active` threshold, `busy` from `gpu_busy`.
pub const GPU_RENDER: &str = "gpu.render";
/// `idle`, `active` or `busy`, per GPU engine class.
pub const GPU_DECODE: &str = "gpu.decode";
/// `idle`, `active` or `busy`, per GPU engine class.
pub const GPU_COMPUTE: &str = "gpu.compute";

/// `none`, `single` or `multi`: cores the subject kept busy on average.
pub const CPU_CORES: &str = "cpu.cores";
/// `none`, `light` or `heavy`: bytes moved to and from storage per second.
pub const IO_RATE: &str = "io.rate";
/// `read`, `write` or `mixed`: which direction dominates heavy IO.
pub const IO_DIRECTION: &str = "io.direction";
/// `sequential` or `random`: average storage request size of heavy IO.
pub const IO_PATTERN: &str = "io.pattern";
/// `none` or `fast`: whether memory use is rising.
pub const MEM_GROWTH: &str = "mem.growth";
/// `none`, `some` or `high`: share of time tasks were stalled waiting for
/// CPU, memory or IO.
pub const PRESSURE_CPU: &str = "pressure.cpu";
/// `none`, `some` or `high`: share of time tasks were stalled waiting for
/// CPU, memory or IO.
pub const PRESSURE_MEMORY: &str = "pressure.memory";
/// `none`, `some` or `high`: share of time tasks were stalled waiting for
/// CPU, memory or IO.
pub const PRESSURE_IO: &str = "pressure.io";

/// Every key a rule condition may use.
pub const ALL: [&str; 37] = [
    WORKLOAD,
    STEAM_APPID,
    UMU_ID,
    STORE,
    HEROIC_APP_NAME,
    HEROIC_APP_SOURCE,
    LUTRIS_GAME_UUID,
    GAMEMODE,
    FLATPAK_ID,
    DESKTOP_ID,
    UNIT,
    RPM,
    EXE,
    TITLE,
    COMM,
    CMDLINE,
    CGROUP,
    DESKTOP_CATEGORY,
    AGENT_CLASS,
    LAUNCH,
    ATTENTION,
    FULLSCREEN,
    AUDIO_ROLE,
    AUDIO_CATEGORY,
    AUDIO_PLAYBACK,
    AUDIO_CAPTURING,
    GPU_RENDER,
    GPU_DECODE,
    GPU_COMPUTE,
    CPU_CORES,
    IO_RATE,
    IO_DIRECTION,
    IO_PATTERN,
    MEM_GROWTH,
    PRESSURE_CPU,
    PRESSURE_MEMORY,
    PRESSURE_IO,
];

/// Position of an identity key in the specificity order; `0` is the most
/// specific. `None` for a key that is not an identity key.
pub fn specificity(key: &str) -> Option<usize> {
    IDENTITY.iter().position(|known| *known == key)
}

/// Whether `key` is part of [`ALL`].
pub fn is_known(key: &str) -> bool {
    ALL.contains(&key)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_key_is_unique_and_listed_once() {
        let mut sorted = ALL;
        sorted.sort_unstable();
        let unique: Vec<&str> = {
            let mut v = sorted.to_vec();
            v.dedup();
            v
        };
        assert_eq!(unique.len(), ALL.len(), "duplicate attribute key");
        assert_eq!(ALL.len(), IDENTITY.len() + 17);
        for key in IDENTITY {
            assert!(is_known(key));
            assert!(specificity(key).is_some());
        }
        for key in ALL.iter().filter(|key| !IDENTITY.contains(key)) {
            assert_eq!(specificity(key), None, "{key} is not an identity key");
        }
    }

    #[test]
    fn specificity_follows_the_documented_order() {
        let mut keys: Vec<&str> = IDENTITY.to_vec();
        keys.sort_by_key(|key| specificity(key));
        assert_eq!(keys, IDENTITY.to_vec());
        assert_eq!(specificity(WORKLOAD), Some(0));
        assert_eq!(specificity(LAUNCH), Some(IDENTITY.len() - 1));
    }
}
