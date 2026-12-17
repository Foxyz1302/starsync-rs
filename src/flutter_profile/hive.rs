//! Read-only Hive CE frames. Only built-in types used by the Flutter
//! stores are accepted. Never recover a torn tail during migration.
use crate::state::settings::base64_encode;
use serde_json::{Map, Value};
use std::io::{self, ErrorKind::InvalidData};

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> io::Result<&'a [u8]> {
        let (head, tail) = self.0.split_at_checked(n).ok_or(InvalidData)?;
        self.0 = tail;
        Ok(head)
    }

    fn byte(&mut self) -> io::Result<u8> {
        Ok(self.take(1)?[0])
    }

    fn length(&mut self) -> io::Result<usize> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()) as usize)
    }

    fn string(&mut self, n: usize) -> io::Result<String> {
        Ok(std::str::from_utf8(self.take(n)?)
            .map_err(|_| InvalidData)?
            .to_owned())
    }

    fn key(&mut self) -> io::Result<String> {
        match self.byte()? {
            0 => Ok(self.length()?.to_string()),
            1 => {
                let len = self.byte()?;
                self.string(len.into())
            }
            _ => Err(InvalidData.into()),
        }
    }

    fn value(&mut self, depth: usize, budget: &mut usize) -> io::Result<Value> {
        if depth > 32 || *budget == 0 {
            return Err(InvalidData.into());
        }
        *budget -= 1;
        Ok(match self.byte()? {
            0 => Value::Null,
            kind @ (1 | 2) => {
                // Hive also stores Dart ints as little-endian doubles.
                let n = f64::from_le_bytes(self.take(8)?.try_into().unwrap());
                if !n.is_finite() {
                    return Err(InvalidData.into());
                }
                if kind == 1 {
                    Value::from(n as i64)
                } else {
                    Value::from(n)
                }
            }
            3 => Value::Bool(self.byte()? != 0),
            4 => {
                let len = self.length()?;
                self.string(len)?.into()
            }
            5 => {
                let len = self.length()?;
                base64_encode(self.take(len)?).into()
            }
            9 | 15 => {
                // String lists and sets omit the type marker on each item.
                let len = self.length()?;
                *budget = budget.checked_sub(len).ok_or(InvalidData)?;
                let mut values = Vec::new();
                for _ in 0..len {
                    let n = self.length()?;
                    values.push(self.string(n)?.into());
                }
                Value::Array(values)
            }
            10 | 19 => {
                let mut values = Vec::new();
                for _ in 0..self.length()? {
                    values.push(self.value(depth + 1, budget)?);
                }
                Value::Array(values)
            }
            11 => {
                let mut map = Map::new();
                for _ in 0..self.length()? {
                    let Value::String(key) = self.value(depth + 1, budget)? else {
                        return Err(InvalidData.into());
                    };
                    map.insert(key, self.value(depth + 1, budget)?);
                }
                Value::Object(map)
            }
            _ => return Err(io::Error::new(InvalidData, "unsupported Hive type")),
        })
    }
}

pub(super) fn decode(mut bytes: &[u8]) -> io::Result<Value> {
    let mut map = Map::new();
    let mut budget = 500_000;
    while !bytes.is_empty() {
        let size = Reader(bytes).length()?;
        let (frame, tail) = bytes.split_at_checked(size).ok_or(InvalidData)?;
        if size < 10 {
            return Err(InvalidData.into());
        }
        let (body, checksum) = frame.split_at(size - 4);
        if crc32fast::hash(body).to_le_bytes() != checksum {
            return Err(io::Error::new(InvalidData, "Hive checksum mismatch"));
        }
        let mut r = Reader(&body[4..]);
        let key = r.key()?;
        if r.0.is_empty() {
            map.remove(&key);
        } else {
            let value = r.value(0, &mut budget)?;
            if !r.0.is_empty() {
                return Err(InvalidData.into());
            }
            map.insert(key, value);
        }
        bytes = tail;
    }
    Ok(Value::Object(map))
}
