// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! One line for each event: `t=<unix seconds> event=<name> key=value ...`.

use std::fmt::{Display, Write as _};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

/// The longest value of a line. A reason of the driver can be any text.
const MAX_VALUE: usize = 200;

/// Where the lines go: stdout, for the front in its pod.
#[derive(Clone)]
pub struct Log(Arc<dyn Fn(&str) + Send + Sync>);

impl Log {
    pub fn new(write: impl Fn(&str) + Send + Sync + 'static) -> Self {
        Self(Arc::new(write))
    }

    pub fn line(&self, event: &str) -> Line {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        Line {
            text: format!(
                "t={}.{:03} event={event}",
                now.as_secs(),
                now.subsec_millis()
            ),
            log: self.clone(),
        }
    }
}

pub struct Line {
    text: String,
    log: Log,
}

impl Line {
    /// Adds ` key=value`. A value with a space, a quote or `=` is quoted.
    pub fn kv(mut self, key: &str, value: impl Display) -> Self {
        let value: String = value.to_string().chars().take(MAX_VALUE).collect();
        let plain = !value.is_empty()
            && value
                .bytes()
                .all(|byte| byte.is_ascii_graphic() && !matches!(byte, b'"' | b'=' | b'\\'));
        let _ = if plain {
            write!(self.text, " {key}={value}")
        } else {
            write!(self.text, " {key}={value:?}")
        };
        self
    }

    pub fn emit(self) {
        (self.log.0)(&self.text);
    }
}

#[cfg(test)]
mod tests {
    use super::Log;

    #[test]
    fn quotes_only_the_values_that_need_it() {
        let line = Log::new(|_| {})
            .line("refused")
            .kv("conn", 7)
            .kv("reason", "admit_403:no such route")
            .kv("cause", "a\nb=\"c\"")
            .kv("empty", "");
        let fields = line.text.split_once(' ').unwrap().1;
        assert_eq!(
            fields,
            r#"event=refused conn=7 reason="admit_403:no such route" cause="a\nb=\"c\"" empty="""#
        );
    }
}
