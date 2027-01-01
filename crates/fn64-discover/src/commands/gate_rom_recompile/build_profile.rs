//! Profiles for direct rustc invocations (the generated driver and Rust
//! fallback shards). Cargo profiles govern the runtime separately; C shards
//! compile with the verified host C99 compiler's `-O2` flags.

use clap::ValueEnum;

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
pub(in crate::commands) enum BuildProfile {
    Gate,
    PlayO2,
    PlayO3,
    PlayO2Cgu4,
    PlayO3Cgu4,
    PlayO2Thin,
    PlayO3Thin,
    PlayO2Cgu4Thin,
    PlayO3Cgu4Thin,
    /// The local desktop build: O1, single CGU, no LTO, tuned for this
    /// machine's CPU, so its output is not portable. The runtime must be built
    /// with the same target CPU. Single CGU preserves cross-helper inlining for
    /// 60 FPS runtime parity while O1 trims LLVM compile latency.
    PlayNative,
}

pub(super) struct CompilerFlags {
    pub shard: Vec<&'static str>,
    pub driver: Vec<&'static str>,
}

impl BuildProfile {
    pub(super) fn name(self) -> String {
        self.to_possible_value()
            .expect("profile spelling")
            .get_name()
            .to_owned()
    }

    pub(super) fn flags(self) -> CompilerFlags {
        use BuildProfile::*;
        let (optimization, shard_cgus, thin) = match self {
            Gate => ("opt-level=1", 1, false),
            PlayO2 => ("opt-level=2", 1, false),
            PlayO3 => ("opt-level=3", 1, false),
            PlayO2Cgu4 => ("opt-level=2", 4, false),
            PlayO3Cgu4 => ("opt-level=3", 4, false),
            PlayO2Thin => ("opt-level=2", 1, true),
            PlayO3Thin => ("opt-level=3", 1, true),
            PlayO2Cgu4Thin => ("opt-level=2", 4, true),
            PlayO3Cgu4Thin => ("opt-level=3", 4, true),
            PlayNative => ("opt-level=1", 1, false),
        };
        // Preserve the original gate's argument order and its v1 cache keys.
        let mut driver = vec![
            "--edition=2021",
            "-C",
            optimization,
            "-C",
            "debuginfo=0",
            "-C",
        ];
        let mut shard = driver.clone();
        driver.push(if self == PlayNative {
            "codegen-units=1"
        } else {
            "codegen-units=4"
        });
        shard.push(if shard_cgus == 1 {
            "codegen-units=1"
        } else {
            "codegen-units=4"
        });
        shard.push("--crate-type=rlib");
        if self != Gate {
            // ThinLTO presets perform cross-crate ThinLTO at the final driver
            // link. Disable implicit local ThinLTO on shards so changing shard
            // CGUs alone doesn't enable it.
            shard.extend([
                "-C",
                "lto=off",
                "-C",
                if thin {
                    "embed-bitcode=yes"
                } else {
                    "embed-bitcode=no"
                },
            ]);
            driver.extend(["-C", if thin { "lto=thin" } else { "lto=off" }]);
        }
        if self == PlayNative {
            for flags in [&mut shard, &mut driver] {
                flags.extend(["-C", "target-cpu=native"]);
            }
        }
        CompilerFlags { shard, driver }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gate_flags_stay_pinned() {
        let flags = BuildProfile::Gate.flags();
        assert_eq!(
            flags.shard,
            [
                "--edition=2021",
                "-C",
                "opt-level=1",
                "-C",
                "debuginfo=0",
                "-C",
                "codegen-units=1",
                "--crate-type=rlib"
            ]
        );
        assert_eq!(
            flags.driver,
            [
                "--edition=2021",
                "-C",
                "opt-level=1",
                "-C",
                "debuginfo=0",
                "-C",
                "codegen-units=4"
            ]
        );
    }

    #[test]
    fn play_profiles_cover_the_full_matrix_and_round_trip() {
        let mut combinations = std::collections::BTreeSet::new();
        for &profile in BuildProfile::value_variants() {
            let name = profile.name();
            assert_eq!(BuildProfile::from_str(&name, false).unwrap(), profile);
            if matches!(profile, BuildProfile::Gate | BuildProfile::PlayNative) {
                continue;
            }
            let flags = profile.flags();
            let opt = if name.starts_with("play-o2") {
                "opt-level=2"
            } else {
                "opt-level=3"
            };
            assert!(flags.shard.contains(&opt) && flags.driver.contains(&opt));
            let shard_cgu_flag = if name.contains("cgu4") {
                "codegen-units=4"
            } else {
                "codegen-units=1"
            };
            assert!(flags.shard.contains(&shard_cgu_flag));
            let thin = name.ends_with("-thin");
            assert!(flags.shard.contains(&if thin {
                "embed-bitcode=yes"
            } else {
                "embed-bitcode=no"
            }));
            assert!(flags
                .driver
                .contains(&if thin { "lto=thin" } else { "lto=off" }));
            assert!(combinations.insert((opt, shard_cgu_flag, thin)));
        }
        assert_eq!(combinations.len(), 8);
        let native = BuildProfile::PlayNative.flags();
        assert_eq!(
            native.shard,
            [
                "--edition=2021",
                "-C",
                "opt-level=1",
                "-C",
                "debuginfo=0",
                "-C",
                "codegen-units=1",
                "--crate-type=rlib",
                "-C",
                "lto=off",
                "-C",
                "embed-bitcode=no",
                "-C",
                "target-cpu=native",
            ]
        );
        assert_eq!(
            native.driver,
            [
                "--edition=2021",
                "-C",
                "opt-level=1",
                "-C",
                "debuginfo=0",
                "-C",
                "codegen-units=1",
                "-C",
                "lto=off",
                "-C",
                "target-cpu=native",
            ]
        );
        assert!(BuildProfile::from_str("play-o0", false).is_err());
    }
}
