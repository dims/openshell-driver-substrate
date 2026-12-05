// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Kubernetes quantity strings as millicores and bytes, and the size of a
//! sandbox's micro-VM.

/// The limits of one micro-VM.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Size {
    pub cpu_millicores: i64,
    pub memory_bytes: i64,
}

/// The size of a sandbox: its `cpu_limit` and `memory_limit` where the spec
/// names them, `default` for the rest. Empty means not named. A limit above
/// `largest` is an error.
pub fn size(
    cpu_limit: &str,
    memory_limit: &str,
    default: Size,
    largest: Size,
) -> Result<Size, String> {
    let size = Size {
        cpu_millicores: if cpu_limit.is_empty() {
            default.cpu_millicores
        } else {
            cpu_millicores(cpu_limit).map_err(|e| format!("cpu_limit {e}"))?
        },
        memory_bytes: if memory_limit.is_empty() {
            default.memory_bytes
        } else {
            memory_bytes(memory_limit).map_err(|e| format!("memory_limit {e}"))?
        },
    };
    if size.cpu_millicores > largest.cpu_millicores {
        return Err(format!(
            "cpu_limit {cpu_limit:?} is above the largest size, {} millicores",
            largest.cpu_millicores
        ));
    }
    if size.memory_bytes > largest.memory_bytes {
        return Err(format!(
            "memory_limit {memory_limit:?} is above the largest size, {} bytes",
            largest.memory_bytes
        ));
    }
    Ok(size)
}

fn digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

/// A Kubernetes CPU quantity as millicores: "2", "0.5", "500m". Finer than a
/// millicore, zero, or signed is rejected.
pub fn cpu_millicores(q: &str) -> Result<i64, String> {
    parse_cpu(q)
        .ok_or_else(|| format!("{q:?}: expected a positive quantity such as 2, 0.5 or 500m"))
}

fn parse_cpu(q: &str) -> Option<i64> {
    if let Some(m) = q.strip_suffix('m') {
        if !digits(m) {
            return None;
        }
        return m.parse::<i64>().ok().filter(|v| *v > 0);
    }
    let (whole, frac) = q.split_once('.').unwrap_or((q, ""));
    if !digits(whole) || frac.len() > 3 || !frac.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let whole: i64 = whole.parse().ok()?;
    let frac: i64 = if frac.is_empty() {
        0
    } else {
        format!("{frac:0<3}").parse().ok()?
    };
    whole
        .checked_mul(1000)?
        .checked_add(frac)
        .filter(|v| *v > 0)
}

/// A Kubernetes memory quantity as bytes: an unsigned integer, with a binary
/// (Ki, Mi, Gi, Ti) or decimal (k, M, G, T) suffix or none.
pub fn memory_bytes(q: &str) -> Result<i64, String> {
    parse_memory(q).ok_or_else(|| {
        format!("{q:?}: expected a positive integer, with Ki, Mi, Gi, Ti, k, M, G or T")
    })
}

fn parse_memory(q: &str) -> Option<i64> {
    const SUFFIXES: [(&str, i64); 8] = [
        ("Ki", 1 << 10),
        ("Mi", 1 << 20),
        ("Gi", 1 << 30),
        ("Ti", 1 << 40),
        ("k", 1_000),
        ("M", 1_000_000),
        ("G", 1_000_000_000),
        ("T", 1_000_000_000_000),
    ];
    let (number, scale) = SUFFIXES
        .iter()
        .find_map(|(suffix, scale)| q.strip_suffix(suffix).map(|n| (n, *scale)))
        .unwrap_or((q, 1));
    if !digits(number) {
        return None;
    }
    number
        .parse::<i64>()
        .ok()?
        .checked_mul(scale)
        .filter(|v| *v > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kubernetes_quantities() {
        for (q, want) in [
            ("2", Some(2000)),
            ("500m", Some(500)),
            ("0.5", Some(500)),
            ("1.25", Some(1250)),
            ("0", None),
            ("x", None),
            ("1.2345", None),
            ("-0.5", None),
            ("+1", None),
            ("9223372036854775807", None),
        ] {
            assert_eq!(cpu_millicores(q).ok(), want, "cpu {q:?}");
        }
        for (q, want) in [
            ("256Mi", Some(256 << 20)),
            ("1Gi", Some(1 << 30)),
            ("1k", Some(1000)),
            ("1G", Some(1_000_000_000)),
            ("12", Some(12)),
            ("1Gib", None),
            ("0", None),
            ("-1Gi", None),
        ] {
            assert_eq!(memory_bytes(q).ok(), want, "memory {q:?}");
        }
    }
}
