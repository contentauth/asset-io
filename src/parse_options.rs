// Copyright 2026 Adobe. All rights reserved.
// This file is licensed to you under the Apache License,
// Version 2.0 (http://www.apache.org/licenses/LICENSE-2.0)
// or the MIT license (http://opensource.org/licenses/MIT),
// at your option.

use std::{
    any::{Any, TypeId},
    collections::HashMap,
    sync::Arc,
};

/// Container-specific options for parsing an asset.
///
/// Options are typed and container-defined. A handler ignores extensions it
/// does not recognize. Most callers use the default, strict parsing behavior.
#[derive(Clone, Default)]
pub struct ParseOptions {
    extensions: HashMap<TypeId, Arc<dyn Any + Send + Sync>>,
}

impl std::fmt::Debug for ParseOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "ParseOptions({})", self.extensions.len())
    }
}

impl ParseOptions {
    /// Create a new options builder with no container-specific options.
    pub fn new() -> Self {
        Self::default()
    }

    /// Attach an option defined by a container. One value is kept per type; a
    /// later value of the same type replaces the earlier one.
    pub fn set_extension<T: Any + Send + Sync>(mut self, value: T) -> Self {
        self.extensions.insert(TypeId::of::<T>(), Arc::new(value));
        self
    }

    /// The option of type `T`, if one was set with [`set_extension`](Self::set_extension).
    pub fn extension<T: Any + Send + Sync>(&self) -> Option<&T> {
        self.extensions
            .get(&TypeId::of::<T>())
            .and_then(|value| value.downcast_ref::<T>())
    }

    /// Forget the option of type `T`.
    pub fn clear_extension<T: Any + Send + Sync>(mut self) -> Self {
        self.extensions.remove(&TypeId::of::<T>());
        self
    }
}
