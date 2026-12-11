// Copyright 2026 Adobe. All rights reserved.
// This file is licensed to you under the Apache License,
// Version 2.0 (http://www.apache.org/licenses/LICENSE-2.0)
// or the MIT license (http://opensource.org/licenses/MIT),
// at your option.

use crate::ByteRange;

/// A non-fatal issue found while parsing an asset.
///
/// Diagnostics are reported on [`Structure`](crate::Structure). A parser may
/// continue when it can safely describe the available bytes, leaving the caller
/// to decide whether the issue is acceptable.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ParseDiagnostic {
    code: &'static str,
    message: String,
    range: Option<ByteRange>,
}

impl ParseDiagnostic {
    /// Create a non-fatal warning with a stable code and optional affected range.
    pub fn warning(
        code: &'static str,
        message: impl Into<String>,
        range: Option<ByteRange>,
    ) -> Self {
        Self {
            code,
            message: message.into(),
            range,
        }
    }

    /// Stable identifier for this kind of diagnostic.
    pub fn code(&self) -> &'static str {
        self.code
    }

    /// Human-readable explanation.
    pub fn message(&self) -> &str {
        &self.message
    }

    /// Affected byte range, if the parser can identify one.
    pub fn range(&self) -> Option<ByteRange> {
        self.range
    }
}
