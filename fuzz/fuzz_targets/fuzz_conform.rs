// Copyright 2026 Adobe. All rights reserved.
// This file is licensed to you under the Apache License,
// Version 2.0 (http://www.apache.org/licenses/LICENSE-2.0)
// or the MIT license (http://opensource.org/licenses/MIT),
// at your option.

// Unless required by applicable law or agreed to in writing,
// this software is distributed on an "AS IS" BASIS, WITHOUT
// WARRANTIES OR REPRESENTATIONS OF ANY KIND, either express or
// implied. See the LICENSE-MIT and LICENSE-APACHE files for the
// specific language governing permissions and limitations under
// each license.

#![no_main]

use std::io::Cursor;

use asset_io::{container_api, testing::Conformance, HandlerRegistry, Structure};
use libfuzzer_sys::fuzz_target;

// Whatever parses must keep the promises every handler makes: the structure tiles
// the stream, a write that changes nothing is byte-identical, plan, write and
// stepper agree, the sink sees every byte once, and what was set reads back.
fuzz_target!(|data: &[u8]| {
    let registry = HandlerRegistry::builtin();
    let mut src = Cursor::new(data);
    let structure = match Structure::parse(&registry, &mut src, None) {
        Ok(s) => s,
        Err(_) => match Structure::parse(&registry, &mut src, Some("svg")) {
            Ok(s) => s,
            Err(_) => return,
        },
    };
    let handler = if structure.container_id() == asset_io::containers::tiff::ID {
        asset_io::containers::tiff::handler()
    } else {
        container_api::handler(&structure).clone()
    };
    let mut checks = Conformance::new(handler)
        .c2pa(Some(asset_io::testing::c2pa_store_of_len(200)))
        .mutations(false);
    if structure.container_id() == asset_io::containers::zip::ID {
        checks = checks
            .xmp(None)
            .patch_exclusions(asset_io::containers::zip::manifest_mutable_ranges);
    }
    checks.check_if_parses("fuzz input", data);
});
