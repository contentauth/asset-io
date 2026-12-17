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

//! Stream filters: Identity Crypt and the FlateDecode parameters a dictionary gives. The
//! decoding itself is the core's (see [`TransferEncoding`]), except for a stream with
//! several Flate layers.

use super::lexer::{invalid, Dictionary, Value};
use crate::{
    transfer::{inflate, undo_png_predictor, MAX_DECODED_LEN},
    Error, Result, TransferEncoding,
};

/// The most Flate layers a stream may have.
pub(super) const MAX_LAYERS: usize = 8;

/// The prefix of the label of a stream with several Flate layers; the layer count
/// follows it.
const LAYERED: &str = "FlateDecode*";

/// How a stream is encoded: Flate, then optionally a PNG predictor over rows of
/// `columns` single-byte samples. Unfiltered and Identity Crypt streams have no `Decode`.
///
/// A stream may repeat the filter (`[/FlateDecode /FlateDecode]`), each layer
/// decoded once. Such a stream has no predictor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Decode {
    pub(super) predictor: u8,
    pub(super) columns: u32,
    pub(super) layers: u8,
}

impl Decode {
    /// What the stream dictionary says about the encoding, consuming those keys.
    pub(super) fn from_dictionary(dict: &mut Dictionary) -> Result<Option<Self>> {
        if dict.contains_key(b"F".as_slice()) {
            return Err(Error::UnsupportedFeature("PDF external streams"));
        }
        let filter = dict.remove(b"Filter".as_slice());
        let parameters = dict.remove(b"DecodeParms".as_slice());
        if let Some(Value::Array(filters)) = &filter {
            if filters.len() > 1 {
                return Self::layered(filters, parameters).map(Some);
            }
        }
        let filter = match filter {
            Some(Value::Array(mut filters)) if filters.len() == 1 => filters.remove(0),
            Some(value) => value,
            None => Value::Null,
        };
        let parameters = match parameters {
            Some(Value::Array(mut parameters)) if parameters.len() == 1 => parameters.remove(0),
            Some(value) => value,
            None => Value::Null,
        };
        if matches!(filter, Value::Null) {
            if !matches!(parameters, Value::Null) {
                return Err(invalid("DecodeParms without a filter"));
            }
            return Ok(None);
        }
        let crypt = filter.is_name(b"Crypt");
        if !crypt && !filter.is_name(b"FlateDecode") && !filter.is_name(b"Fl") {
            return Err(Error::UnsupportedFeature(
                "PDF stream filter (only FlateDecode and Identity Crypt are supported)",
            ));
        }
        let mut parameters = match parameters {
            Value::Null => Dictionary::new(),
            value => value.dictionary()?,
        };
        if crypt {
            if parameters
                .remove(b"Type".as_slice())
                .is_some_and(|value| !value.is_name(b"CryptFilterDecodeParms"))
            {
                return Err(invalid("unexpected Crypt DecodeParms type"));
            }
            match parameters.remove(b"Name".as_slice()) {
                None => return Ok(None),
                Some(Value::Name(name)) if name == b"Identity" => return Ok(None),
                Some(Value::Name(_)) => {
                    return Err(Error::UnsupportedFeature("PDF non-Identity Crypt filter"));
                }
                Some(_) => return Err(invalid("Crypt filter Name must be a name")),
            }
        }
        let mut take = |key: &[u8], default: u64| -> Result<u64> {
            Ok(parameters
                .remove(key)
                .map(Value::integer)
                .transpose()?
                .unwrap_or(default))
        };
        let predictor = take(b"Predictor", 1)?;
        let columns = take(b"Columns", 1)?;
        let colors = take(b"Colors", 1)?;
        let bits = take(b"BitsPerComponent", 8)?;
        if predictor != 1 && (!(10..=15).contains(&predictor) || colors != 1 || bits != 8) {
            return Err(Error::UnsupportedFeature(
                "PDF predictor (requires 8-bit single-component PNG rows)",
            ));
        }
        if columns == 0 || columns > 65536 {
            return Err(invalid("predictor row size limit exceeded"));
        }
        Ok(Some(Self {
            predictor: predictor as u8,
            columns: columns as u32,
            layers: 1,
        }))
    }

    /// A stream with several filters, which must all be Flate with no parameters.
    fn layered(filters: &[Value], parameters: Option<Value>) -> Result<Self> {
        if filters.len() > MAX_LAYERS {
            return Err(Error::UnsupportedFeature("PDF stream filter layer limit"));
        }
        if !filters
            .iter()
            .all(|f| f.is_name(b"FlateDecode") || f.is_name(b"Fl"))
        {
            return Err(Error::UnsupportedFeature(
                "PDF stream filter chain (only repeated FlateDecode is supported)",
            ));
        }
        let plain = |value: &Value| match value {
            Value::Null => true,
            Value::Dictionary(dict) => dict.is_empty(),
            _ => false,
        };
        let no_parameters = match &parameters {
            None => true,
            Some(Value::Array(all)) => all.len() <= filters.len() && all.iter().all(plain),
            Some(value) => plain(value),
        };
        if !no_parameters {
            return Err(Error::UnsupportedFeature(
                "PDF DecodeParms on a stream with several filters",
            ));
        }
        Ok(Self {
            predictor: 1,
            columns: 1,
            layers: filters.len() as u8,
        })
    }

    /// The transfer encoding of an item stored this way. A stream with several
    /// layers is not one the core decodes: [`decode`](Self::decode) does.
    pub(super) fn transfer(self) -> TransferEncoding {
        if self.layers > 1 {
            return TransferEncoding::unknown(&format!("{LAYERED}{}", self.layers))
                .unwrap_or(TransferEncoding::Identity);
        }
        TransferEncoding::Zlib {
            png_predictor_columns: (self.predictor != 1).then_some(self.columns),
        }
    }

    /// The layer count of a transfer encoding made by [`transfer`](Self::transfer).
    pub(super) fn layers_of(transfer: &TransferEncoding) -> Option<u8> {
        transfer
            .unknown_name()?
            .strip_prefix(LAYERED)?
            .parse()
            .ok()
            .filter(|n| (2..=MAX_LAYERS as u8).contains(n))
    }

    /// The content of `stored`, with every layer undone. Each layer is bounded by
    /// [`MAX_DECODED_LEN`].
    pub(super) fn decode(self, stored: Vec<u8>) -> Result<Vec<u8>> {
        if self.layers <= 1 {
            return self.transfer().decode(stored);
        }
        Self::inflate_layers(self.layers, stored)
    }

    /// `stored` with `layers` Flate layers undone.
    pub(super) fn inflate_layers(layers: u8, stored: Vec<u8>) -> Result<Vec<u8>> {
        let mut data = stored;
        for _ in 0..layers {
            data = inflate(&data, MAX_DECODED_LEN, None)?;
        }
        Ok(data)
    }

    /// Undo the PNG predictor of decoded data, if there is one.
    pub(super) fn undo_predictor(self, data: Vec<u8>) -> Result<Vec<u8>> {
        if self.predictor == 1 {
            return Ok(data);
        }
        undo_png_predictor(data, self.columns)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_map_to_transfer_encodings_and_others_are_refused() {
        let d = Decode {
            predictor: 12,
            columns: 3,
            layers: 1,
        };
        assert_eq!(
            d.transfer(),
            TransferEncoding::Zlib {
                png_predictor_columns: Some(3)
            }
        );
        assert_eq!(d.undo_predictor(vec![1, 10, 1, 1]).unwrap(), [10, 11, 12]);
        let plain = Decode {
            predictor: 1,
            columns: 1,
            layers: 1,
        };
        assert_eq!(
            plain.transfer(),
            TransferEncoding::Zlib {
                png_predictor_columns: None
            }
        );

        let mut dict = Dictionary::new();
        dict.insert(b"Filter".to_vec(), Value::Name(b"LZWDecode".to_vec()));
        assert!(matches!(
            Decode::from_dictionary(&mut dict),
            Err(Error::UnsupportedFeature(_))
        ));
        let mut dict = Dictionary::new();
        assert_eq!(Decode::from_dictionary(&mut dict).unwrap(), None);
    }
}
