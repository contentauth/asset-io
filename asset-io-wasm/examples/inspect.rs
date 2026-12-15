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

//! Native blocking oracle for the JavaScript tests. It uses the ordinary
//! blocking API, so the tests compare Wasm driven by JavaScript I/O with a
//! separate run of the same core.
//!
//! ```text
//! inspect FILE [FORMAT]                     geometry summary (JSON)
//! inspect --store FILL                      a test C2PA store, to stdout
//! inspect --write IN OUT XMP STORE [FORMAT] write IN with XMP and STORE set
//! inspect --patch FILE STORE [FORMAT]       fill FILE's C2PA placeholder in place
//! ```

use std::{
    env,
    fs::{self, File, OpenOptions},
    io::Write,
};

use asset_io::{testing::c2pa_store, Asset, NullSink, Updates};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn open(path: &str, format: Option<&str>) -> Result<Asset<File>> {
    Ok(Asset::open(File::open(path)?, format)?)
}

fn main() -> Result<()> {
    let args: Vec<String> = env::args().skip(1).collect();
    let arg = |i: usize| -> Result<&str> {
        args.get(i)
            .map(String::as_str)
            .ok_or_else(|| "missing argument; see the source for usage".into())
    };
    match arg(0)? {
        "--store" => {
            let fill: u8 = arg(1)?.parse()?;
            std::io::stdout().write_all(&c2pa_store(&[&[fill; 64]]))?;
        }
        "--write" => {
            let asset = open(arg(1)?, args.get(5).map(String::as_str))?;
            let updates = Updates::new()
                .set_xmp(fs::read(arg(3)?)?)
                .set_c2pa(fs::read(arg(4)?)?);
            asset.write(&mut File::create(arg(2)?)?, &updates, &mut NullSink)?;
        }
        "--patch" => {
            let format = args.get(3).map(String::as_str);
            let structure = open(arg(1)?, format)?.into_parts().0;
            let mut file = OpenOptions::new().read(true).write(true).open(arg(1)?)?;
            structure.patch_c2pa_store(&mut file, &fs::read(arg(2)?)?)?;
        }
        path => {
            let asset = open(path, args.get(1).map(String::as_str))?;
            println!("{}", asset_io_wasm::inspection_summary(asset.structure()));
        }
    }
    Ok(())
}
