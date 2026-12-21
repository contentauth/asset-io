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

use asset_io::{HandlerRegistry, Structure};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    // Any input must parse or return an error; never panic.
    let registry = HandlerRegistry::builtin();
    let mut src = Cursor::new(data);
    // SVG is not detected by content, so ask for it by name when nothing else fits.
    let structure = match Structure::parse(&registry, &mut src, None) {
        Ok(s) => s,
        Err(_) => match Structure::parse(&registry, &mut src, Some("svg")) {
            Ok(s) => s,
            Err(_) => return,
        },
    };

    // Read what the structure describes.
    for e in structure.items() {
        let _ = structure.read_item(&mut src, e);
    }
    // Hierarchical traversal.
    let _ = structure.walk(&mut src, |_| Ok(()));
    if structure.container_id() == asset_io::containers::bmff::ID {
        let layout = asset_io::containers::bmff::fragment_layout(&structure)
            .expect("a parsed BMFF structure has a fragment layout");
        let mut end = layout.prefix().map_or(0, |prefix| prefix.end());
        for fragment in layout.fragments() {
            assert_eq!(fragment.range().offset(), end);
            assert_eq!(fragment.moof().offset(), end);
            assert!(fragment.moof().end() <= fragment.range().end());
            assert!(fragment.segments().end <= structure.segments().len());
            end = fragment.range().end();
        }
        assert_eq!(end, structure.total_size());
        if let Ok(tables) = asset_io::containers::bmff::sample_tables(&structure, &mut src) {
            for track in tables.tracks() {
                for sample in [0, 1, track.sample_count(), u32::MAX] {
                    let _ = track.sample_range(sample);
                }
                let _ = track.chunk_ranges(4096);
            }
        }
    }
});
