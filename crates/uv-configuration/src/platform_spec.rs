//! User-facing CLI value types for `uv download --platform/--machine/--glibc`.
//!
//! Parsing, early validation, and interpreter-dependent target composition share these rules.

use std::fmt;
use std::str::FromStr;

use crate::TargetTriple;
#[cfg(feature = "clap")]
use clap::ValueEnum;
use serde::Deserialize;
use serde::de::value::{Error as DeserializeError, StrDeserializer};
use uv_platform_tags::{Arch, Os, Platform};

/// User-facing OS value accepted by `uv download --platform`.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum PlatformOs {
    Linux,
    Windows,
    Macos,
}

impl FromStr for PlatformOs {
    type Err = String;
    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "linux" => Ok(Self::Linux),
            "windows" | "win32" => Ok(Self::Windows),
            "macos" | "darwin" | "osx" => Ok(Self::Macos),
            other => Err(format!(
                "unknown platform `{other}`; expected one of `linux`, `windows`, `macos`"
            )),
        }
    }
}

impl fmt::Display for PlatformOs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = match self {
            Self::Linux => "linux",
            Self::Windows => "windows",
            Self::Macos => "macos",
        };
        f.write_str(name)
    }
}

/// Parse a user-supplied `--machine` value into an [`Arch`].
pub fn parse_machine(raw: &str) -> Result<Arch, String> {
    let lowered = raw.trim().to_ascii_lowercase();
    match lowered.as_str() {
        "amd64" | "x86-64" | "x64" => Ok(Arch::X86_64),
        "arm64" => Ok(Arch::Aarch64),
        other => other.parse(),
    }
}

/// Parse `MAJOR.MINOR` or `MAJOR_MINOR` into a glibc `(major, minor)` tuple.
pub fn parse_glibc(raw: &str) -> Result<(u16, u16), String> {
    let trimmed = raw.trim();
    let parts: Vec<&str> = if trimmed.contains('.') {
        trimmed.split('.').collect()
    } else if trimmed.contains('_') {
        trimmed.split('_').collect()
    } else {
        return Err(format!(
            "invalid glibc version `{raw}`; expected `MAJOR.MINOR` (e.g. `2.28`)"
        ));
    };
    if parts.len() != 2 {
        return Err(format!(
            "invalid glibc version `{raw}`; expected `MAJOR.MINOR` (e.g. `2.28`)"
        ));
    }
    let major = parts[0]
        .parse::<u16>()
        .map_err(|_| format!("invalid glibc major `{}`", parts[0]))?;
    let minor = parts[1]
        .parse::<u16>()
        .map_err(|_| format!("invalid glibc minor `{}`", parts[1]))?;
    Ok((major, minor))
}

/// Resolve convenience flags through the upstream target representation.
///
/// With no interpreter platform yet, validate what is known and defer targets
/// that still need the interpreter's OS or architecture.
pub fn resolve_python_platform(
    explicit: Option<TargetTriple>,
    platform: Option<PlatformOs>,
    machine: Option<Arch>,
    glibc: Option<(u16, u16)>,
    native: Option<&Platform>,
) -> Result<Option<TargetTriple>, String> {
    if let Some(explicit) = explicit {
        return Ok(Some(explicit));
    }
    if platform.is_none() && machine.is_none() && glibc.is_none() {
        return Ok(None);
    }

    let os = if let Some(platform) = platform {
        platform
    } else if glibc.is_some() {
        PlatformOs::Linux
    } else {
        let Some(native) = native else {
            return Ok(None);
        };
        match native.os() {
            Os::Manylinux { .. } | Os::Musllinux { .. } => PlatformOs::Linux,
            Os::Windows => PlatformOs::Windows,
            Os::Macos { .. } => PlatformOs::Macos,
            Os::FreeBsd { .. }
            | Os::NetBsd { .. }
            | Os::OpenBsd { .. }
            | Os::Dragonfly { .. }
            | Os::Illumos { .. }
            | Os::Haiku { .. }
            | Os::Android { .. }
            | Os::Ios { .. }
            | Os::Pyodide { .. }
            | Os::PyEmscripten { .. } => {
                return Err(format!(
                    "use --python-platform to override targets on {}",
                    native.os()
                ));
            }
        }
    };
    if glibc.is_some() && os != PlatformOs::Linux {
        return Err("--glibc is only valid with --platform=linux".to_owned());
    }

    let Some(arch) = machine.or_else(|| native.map(Platform::arch)) else {
        return Ok(None);
    };
    let parse =
        |name: &str| TargetTriple::deserialize(StrDeserializer::<DeserializeError>::new(name));
    let name = match os {
        PlatformOs::Windows => format!("{arch}-pc-windows-msvc"),
        PlatformOs::Macos => format!("{arch}-apple-darwin"),
        PlatformOs::Linux
            if platform.is_none()
                && glibc.is_none()
                && native.is_some_and(|native| matches!(native.os(), Os::Musllinux { .. })) =>
        {
            format!("{arch}-unknown-linux-musl")
        }
        PlatformOs::Linux if arch == Arch::Riscv64 => "riscv64-unknown-linux".to_owned(),
        PlatformOs::Linux => {
            format!(
                "{}-unknown-linux-gnu",
                arch.name().replace("ppc", "powerpc")
            )
        }
    };
    let target = parse(&name).map_err(|_| format!("unsupported target: {name}"))?;

    if let Some((major, minor)) = glibc {
        if let Os::Manylinux {
            major: default_major,
            minor: default_minor,
        } = target.platform().os()
            && (*default_major, *default_minor) == (major, minor)
        {
            return Ok(Some(target));
        }
        return parse(&format!("{arch}-manylinux_{major}_{minor}"))
            .map(Some)
            .map_err(|_| format!("unsupported manylinux target: {arch} + glibc {major}.{minor}"));
    }
    Ok(Some(target))
}

/// Validate convenience flags before interpreter discovery, resolving complete targets.
#[cfg(feature = "clap")]
pub fn validate_python_platform(
    explicit: Option<TargetTriple>,
    platform: Option<PlatformOs>,
    machine: Option<Arch>,
    glibc: Option<(u16, u16)>,
) -> Result<Option<TargetTriple>, String> {
    let target = resolve_python_platform(explicit, platform, machine, glibc, None)?;
    if target.is_some() {
        return Ok(target);
    }
    if platform.is_some() || machine.is_some() || glibc.is_some() {
        let supported = TargetTriple::value_variants().iter().any(|target| {
            resolve_python_platform(None, platform, machine, glibc, Some(&target.platform()))
                .is_ok()
        });
        if !supported {
            return Err(
                "unsupported target combination for --platform, --machine and --glibc".to_owned(),
            );
        }
    }

    Ok(None)
}

#[cfg(test)]
mod target_tests {
    use super::resolve_python_platform;
    use super::{PlatformOs, TargetTriple};
    use test_case::test_case;
    use uv_platform_tags::{Arch, Os, Platform};

    #[test_case(Arch::X86_64, TargetTriple::X8664UnknownLinuxGnu; "x86_64")]
    #[test_case(Arch::Aarch64, TargetTriple::Aarch64UnknownLinuxGnu; "aarch64")]
    #[test_case(Arch::S390X, TargetTriple::S390XUnknownLinuxGnu; "s390x")]
    #[test_case(Arch::Powerpc64Le, TargetTriple::Powerpc64LeUnknownLinuxGnu; "ppc64le")]
    #[test_case(Arch::LoongArch64, TargetTriple::LoongArch64UnknownLinuxGnu; "loongarch64")]
    #[test_case(Arch::Riscv64, TargetTriple::Riscv64UnknownLinuxGnu; "riscv64")]
    fn upstream_linux_defaults(arch: Arch, expected: TargetTriple) -> Result<(), String> {
        let native = Platform::new(
            Os::Manylinux {
                major: 2,
                minor: 34,
            },
            Arch::X86_64,
        );
        assert_eq!(
            resolve_python_platform(
                None,
                Some(PlatformOs::Linux),
                Some(arch),
                None,
                Some(&native)
            )?,
            Some(expected)
        );
        Ok(())
    }

    #[test]
    fn native_platform_is_not_overridden() -> Result<(), String> {
        let native = Platform::new(
            Os::Manylinux {
                major: 2,
                minor: 34,
            },
            Arch::S390X,
        );
        assert_eq!(
            resolve_python_platform(None, None, None, None, Some(&native))?,
            None
        );
        Ok(())
    }

    #[test]
    fn explicit_target_takes_precedence() -> Result<(), String> {
        let native = Platform::new(Os::Windows, Arch::X86_64);
        assert_eq!(
            resolve_python_platform(
                Some(TargetTriple::Aarch64Manylinux228),
                Some(PlatformOs::Windows),
                Some(Arch::S390X),
                Some((2, 99)),
                Some(&native),
            )?,
            Some(TargetTriple::Aarch64Manylinux228)
        );
        Ok(())
    }

    #[test]
    fn standalone_glibc_selects_linux() -> Result<(), String> {
        let native = Platform::new(
            Os::Macos {
                major: 14,
                minor: 0,
            },
            Arch::Aarch64,
        );
        assert_eq!(
            resolve_python_platform(None, None, None, Some((2, 17)), Some(&native))?,
            Some(TargetTriple::Aarch64Manylinux217)
        );
        Ok(())
    }

    #[test]
    fn standalone_machine_retains_musl() -> Result<(), String> {
        let native = Platform::new(Os::Musllinux { major: 1, minor: 2 }, Arch::X86_64);
        assert_eq!(
            resolve_python_platform(None, None, Some(Arch::Aarch64), None, Some(&native))?,
            Some(TargetTriple::Aarch64UnknownLinuxMusl)
        );
        Ok(())
    }

    #[test]
    fn standalone_riscv64_does_not_replace_musl_with_gnu() {
        let native = Platform::new(Os::Musllinux { major: 1, minor: 2 }, Arch::X86_64);
        let result = resolve_python_platform(None, None, Some(Arch::Riscv64), None, Some(&native));
        assert!(result.is_err());
    }

    #[test]
    fn default_glibc_and_explicit_glibc_are_equivalent() -> Result<(), String> {
        let native = Platform::new(
            Os::Manylinux {
                major: 2,
                minor: 34,
            },
            Arch::X86_64,
        );
        assert_eq!(
            resolve_python_platform(
                None,
                Some(PlatformOs::Linux),
                Some(Arch::Aarch64),
                Some((2, 28)),
                Some(&native)
            )?,
            Some(TargetTriple::Aarch64UnknownLinuxGnu)
        );
        assert_eq!(
            resolve_python_platform(
                None,
                None,
                Some(Arch::Riscv64),
                Some((2, 39)),
                Some(&native)
            )?,
            Some(TargetTriple::Riscv64UnknownLinuxGnu)
        );
        Ok(())
    }

    #[test]
    fn invalid_combinations_fail() {
        let native = Platform::new(Os::Windows, Arch::X86_64);
        assert!(
            resolve_python_platform(
                None,
                Some(PlatformOs::Windows),
                None,
                Some((2, 28)),
                Some(&native)
            )
            .is_err()
        );
        assert!(
            resolve_python_platform(
                None,
                Some(PlatformOs::Linux),
                None,
                Some((2, 99)),
                Some(&native)
            )
            .is_err()
        );
    }

    #[test_case(PlatformOs::Windows, Arch::X86, TargetTriple::I686PcWindowsMsvc; "windows_x86")]
    #[test_case(PlatformOs::Windows, Arch::Aarch64, TargetTriple::Aarch64PcWindowsMsvc; "windows_arm64")]
    #[test_case(PlatformOs::Macos, Arch::X86_64, TargetTriple::X8664AppleDarwin; "macos_x86_64")]
    fn upstream_system_targets(
        os: PlatformOs,
        arch: Arch,
        expected: TargetTriple,
    ) -> Result<(), String> {
        let native = Platform::new(Os::Windows, Arch::X86_64);
        assert_eq!(
            resolve_python_platform(None, Some(os), Some(arch), None, Some(&native))?,
            Some(expected)
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn os_from_str_normalizes_case_and_aliases() {
        for good in ["linux", "Linux", "LINUX"] {
            assert_eq!(good.parse::<PlatformOs>(), Ok(PlatformOs::Linux));
        }
        for good in ["windows", "Windows", "WINDOWS", "win32", "Win32"] {
            assert_eq!(good.parse::<PlatformOs>(), Ok(PlatformOs::Windows));
        }
        for good in ["macos", "MacOS", "darwin", "Darwin", "osx"] {
            assert_eq!(good.parse::<PlatformOs>(), Ok(PlatformOs::Macos));
        }
        assert!("solaris".parse::<PlatformOs>().is_err());
    }

    #[test]
    fn machine_parses_aliases() {
        for good in ["x86_64", "X86_64", "amd64", "AMD64", "x86-64", "x64"] {
            assert_eq!(parse_machine(good), Ok(Arch::X86_64));
        }
        for good in ["aarch64", "AARCH64", "arm64", "ARM64"] {
            assert_eq!(parse_machine(good), Ok(Arch::Aarch64));
        }
        assert!(parse_machine("mips").is_err());
    }

    #[test]
    fn machine_parses_upstream_architectures() {
        assert_eq!(parse_machine("i686"), Ok(Arch::X86));
        assert_eq!(parse_machine("riscv64"), Ok(Arch::Riscv64));
        assert_eq!(parse_machine("s390x"), Ok(Arch::S390X));
        assert_eq!(parse_machine("ppc64le"), Ok(Arch::Powerpc64Le));
        assert_eq!(parse_machine("loongarch64"), Ok(Arch::LoongArch64));
    }

    #[test]
    fn glibc_parses_dot_and_underscore() {
        assert_eq!(parse_glibc("2.28"), Ok((2, 28)));
        assert_eq!(parse_glibc("2_28"), Ok((2, 28)));
        assert!(parse_glibc("2").is_err());
        assert!(parse_glibc("2.2.2").is_err());
        assert!(parse_glibc("two.two").is_err());
    }
}
