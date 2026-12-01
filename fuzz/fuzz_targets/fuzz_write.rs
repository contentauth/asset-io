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

use asset_io::{
    containers::bmff::BmffUpdates, HandlerRegistry, ItemKind, NullSink, Structure, Updates,
};
use libfuzzer_sys::fuzz_target;

const XPACKET: &[u8] = b"<?xpacket begin=\"\" id=\"W5M0MpCehiHzreSzNTczkc9d\"?>\
<x:xmpmeta xmlns:x=\"adobe:ns:meta/\"/><?xpacket end=\"w\"?>";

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

    let store = asset_io::testing::c2pa_store(&[b"manifest"]);
    // A member the asset has, if it lists any, and one it does not.
    let member = structure
        .items_of(ItemKind::EmbeddedAsset)
        .find_map(|i| i.uri())
        .unwrap_or("fuzz/member.txt")
        .to_owned();
    let cases = [
        Updates::new().replace_item(ItemKind::EmbeddedAsset, member.as_str(), vec![1; 17]),
        Updates::new().replace_item(ItemKind::EmbeddedAsset, member.as_str(), Vec::new()),
        Updates::new().remove_item(ItemKind::EmbeddedAsset, member.as_str()),
        Updates::new()
            .replace_item(ItemKind::EmbeddedAsset, "fuzz/new.txt", vec![2; 5])
            .set_c2pa(store.clone()),
        Updates::new(),
        Updates::new().set_xmp(b"<test>fuzz</test>".to_vec()),
        Updates::new().set_xmp(XPACKET.to_vec()),
        Updates::new().set_c2pa(store.clone()),
        Updates::new().set_c2pa(store.clone()).as_update(),
        Updates::new().set_merkle(vec![vec![0u8; 8]; 2]),
        Updates::new().set_c2pa(store.clone()).remove_merkle(),
        Updates::new().remove_c2pa(),
        Updates::new().remove_xmp(),
    ];
    for updates in &cases {
        // Cursor<Vec<u8>> is Read + Write + Seek, as BMFF offset patching needs.
        let mut out = Cursor::new(Vec::new());
        let _ = structure.write(&mut src, &mut out, updates, &mut NullSink);
    }
});
