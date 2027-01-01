//! Adds a function to a contract's Wasm: a `__check_auth` that accepts one
//! signature, Twin's, and leaves any other to the contract's own
//! `__check_auth` if it has one.
//!
//! Everything else in the module stays as it is, so the contract's own
//! functions still work.

use anyhow::{anyhow, bail, Result};

const MAGIC: &[u8] = b"\0asm\x01\0\0\0";
const CHECK_AUTH: &[u8] = b"__check_auth";

// Section ids.
const TYPE: u8 = 1;
const IMPORT: u8 = 2;
const FUNCTION: u8 = 3;
const EXPORT: u8 = 7;
const CODE: u8 = 10;

/// The type `(i64, i64, i64) -> i64`: the host passes the payload, the
/// signature and what is being authorized, and expects a value back.
const CHECK_TYPE: &[u8] = &[0x60, 3, 0x7e, 0x7e, 0x7e, 1, 0x7e];

/// `wasm` with a `__check_auth` that accepts `signature`, a host value.
pub fn accepting(wasm: &[u8], signature: u64) -> Result<Vec<u8>> {
    let mut input = Reader(
        wasm.strip_prefix(MAGIC)
            .ok_or_else(|| anyhow!("not a Wasm module"))?,
    );
    let mut sections = Vec::new();
    while !input.0.is_empty() {
        let id = input.byte()?;
        let size = input.number()?;
        sections.push((id, input.take(size)?));
    }
    let section = |id: u8| {
        sections
            .iter()
            .find(|(i, _)| *i == id)
            .map(|(_, body)| Reader(body))
    };
    let count = |id: u8| -> Result<u32> {
        section(id)
            .ok_or_else(|| anyhow!("the Wasm module has no section {id}"))?
            .number()
    };
    let imported = section(IMPORT).map_or(Ok(0), imported_functions)?;
    let new_type = count(TYPE)?;
    let new_function = imported + count(FUNCTION)?;
    let exports = section(EXPORT).ok_or_else(|| anyhow!("the Wasm module exports nothing"))?;
    let (exports, own_check) = exporting(exports, new_function)?;
    count(CODE)?;

    let mut out = MAGIC.to_vec();
    for (id, body) in sections {
        let changed = match id {
            TYPE => Some(appended(body, CHECK_TYPE)?),
            FUNCTION => Some(appended(body, &number(new_type))?),
            EXPORT => Some(exports.clone()),
            CODE => Some(appended(body, &body_of(signature, own_check))?),
            _ => None,
        };
        let body = changed.as_deref().unwrap_or(body);
        out.push(id);
        out.extend(number(u32::try_from(body.len())?));
        out.extend(body);
    }
    Ok(out)
}

/// A section that lists items, with one more at its end.
fn appended(section: &[u8], item: &[u8]) -> Result<Vec<u8>> {
    let mut items = Reader(section);
    let mut out = number(items.number()? + 1);
    out.extend(items.0);
    out.extend(item);
    Ok(out)
}

/// The new function's code: Void if the second argument is `signature`, and
/// otherwise whatever `own_check` says.
fn body_of(signature: u64, own_check: Option<u32>) -> Vec<u8> {
    let mut code = vec![0]; // no locals
    code.extend([0x20, 1]); // local.get 1
    code.push(0x42); // i64.const
    code.extend(signed_number(signature as i64));
    code.extend([0x51, 0x04, 0x7e]); // i64.eq, if (result i64)
    code.extend([0x42, 2, 0x05]); // i64.const 2, the host's Void; else
    match own_check {
        Some(function) => {
            code.extend([0x20, 0, 0x20, 1, 0x20, 2, 0x10]); // its arguments, call
            code.extend(number(function));
        }
        None => code.push(0x00), // unreachable
    }
    code.extend([0x0b, 0x0b]); // end, end
    let mut out = number(code.len() as u32);
    out.extend(code);
    out
}

/// The export section with `__check_auth` naming function `index`, and the
/// function it named before.
fn exporting(mut input: Reader, index: u32) -> Result<(Vec<u8>, Option<u32>)> {
    let mut exports: Vec<u8> = Vec::new();
    let mut kept = 0;
    let mut own_check = None;
    for _ in 0..input.number()? {
        let start = input.0;
        let size = input.number()?;
        let name = input.take(size)?;
        input.byte()?;
        let named = input.number()?;
        if name == CHECK_AUTH {
            own_check = Some(named);
        } else {
            exports.extend(&start[..start.len() - input.0.len()]);
            kept += 1;
        }
    }
    let mut out = number(kept + 1);
    out.extend(exports);
    out.extend(number(CHECK_AUTH.len() as u32));
    out.extend(CHECK_AUTH);
    out.push(0); // a function
    out.extend(number(index));
    Ok((out, own_check))
}

/// How many functions a module imports. They come before its own in the
/// numbering.
fn imported_functions(mut section: Reader) -> Result<u32> {
    let mut functions = 0;
    for _ in 0..section.number()? {
        for _ in 0..2 {
            let size = section.number()?;
            section.take(size)?;
        }
        match section.byte()? {
            0 => {
                section.number()?;
                functions += 1;
            }
            // The host offers a contract functions only.
            _ => bail!("the Wasm module imports something other than functions"),
        }
    }
    Ok(functions)
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn byte(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }

    fn take(&mut self, size: u32) -> Result<&'a [u8]> {
        let size = size as usize;
        if size > self.0.len() {
            bail!("the Wasm module ends early");
        }
        let (taken, rest) = self.0.split_at(size);
        self.0 = rest;
        Ok(taken)
    }

    /// An unsigned LEB128 number.
    fn number(&mut self) -> Result<u32> {
        let mut value = 0u64;
        for shift in (0..35).step_by(7) {
            let byte = self.byte()?;
            value |= u64::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return Ok(u32::try_from(value)?);
            }
        }
        bail!("the Wasm module has a number that is too long")
    }
}

fn number(mut value: u32) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        let byte = (value & 0x7f) as u8;
        value >>= 7;
        if value == 0 {
            out.push(byte);
            return out;
        }
        out.push(byte | 0x80);
    }
}

fn signed_number(mut value: i64) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        let byte = (value & 0x7f) as u8;
        value >>= 7;
        if value == if byte & 0x40 == 0 { 0 } else { -1 } {
            out.push(byte);
            return out;
        }
        out.push(byte | 0x80);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn section(id: u8, body: &[u8]) -> Vec<u8> {
        let mut out = vec![id];
        out.extend(number(body.len() as u32));
        out.extend(body);
        out
    }

    /// One imported function and one of its own, exported as `name`.
    fn module(name: &[u8]) -> Vec<u8> {
        let mut export = vec![1, name.len() as u8];
        export.extend(name);
        export.extend([0, 1]);
        [
            MAGIC.to_vec(),
            section(TYPE, &[1, 0x60, 0, 1, 0x7e]),
            section(IMPORT, &[1, 1, b'x', 1, b'0', 0, 0]),
            section(FUNCTION, &[1, 0]),
            section(EXPORT, &export),
            section(CODE, &[1, 4, 0, 0x42, 1, 0x0b]),
            section(0, b"\x04meta"),
        ]
        .concat()
    }

    fn exports(wasm: &[u8]) -> Vec<(Vec<u8>, u32)> {
        let mut input = Reader(&wasm[MAGIC.len()..]);
        loop {
            let id = input.byte().unwrap();
            let size = input.number().unwrap();
            let body = input.take(size).unwrap();
            if id == EXPORT {
                let mut body = Reader(body);
                return (0..body.number().unwrap())
                    .map(|_| {
                        let size = body.number().unwrap();
                        let name = body.take(size).unwrap().to_vec();
                        body.byte().unwrap();
                        (name, body.number().unwrap())
                    })
                    .collect();
            }
        }
    }

    #[test]
    fn adds_a_check() {
        let patched = accepting(&module(b"run"), 6).unwrap();
        assert_eq!(
            exports(&patched),
            [(b"run".to_vec(), 1), (CHECK_AUTH.to_vec(), 2)]
        );
        // What it does not know stays as it was.
        assert!(patched.ends_with(&section(0, b"\x04meta")));
    }

    #[test]
    fn keeps_the_check_that_is_there_for_other_signatures() {
        let patched = accepting(&module(CHECK_AUTH), 6).unwrap();
        assert_eq!(exports(&patched), [(CHECK_AUTH.to_vec(), 2)]);
        // It calls function 1, the one the export named.
        let falls_through = [0x20, 0, 0x20, 1, 0x20, 2, 0x10, 1, 0x0b, 0x0b];
        assert!(patched
            .windows(falls_through.len())
            .any(|w| w == falls_through));
    }

    /// Runs `__check_auth` in the interpreter the host uses. The module's own
    /// function 1 takes the same arguments and returns 1; None is a trap.
    fn check(wasm: &[u8], signature: i64) -> Option<i64> {
        let engine = wasmi::Engine::default();
        let module = wasmi::Module::new(&engine, wasm).expect("a valid module");
        let mut store = wasmi::Store::new(&engine, ());
        let mut linker = wasmi::Linker::new(&engine);
        linker.func_wrap("x", "0", |_: i64| 0i64).unwrap();
        let instance = linker
            .instantiate(&mut store, &module)
            .unwrap()
            .start(&mut store)
            .unwrap();
        let check = instance
            .get_typed_func::<(i64, i64, i64), i64>(&store, "__check_auth")
            .unwrap();
        check.call(&mut store, (7, signature, 8)).ok()
    }

    #[test]
    fn accepts_only_its_own_signature() {
        let bare = [
            MAGIC.to_vec(),
            section(TYPE, &[1, 0x60, 1, 0x7e, 1, 0x7e]),
            section(IMPORT, &[1, 1, b'x', 1, b'0', 0, 0]),
            section(FUNCTION, &[1, 0]),
            section(EXPORT, &[1, 3, b'r', b'u', b'n', 0, 1]),
            section(CODE, &[1, 4, 0, 0x42, 1, 0x0b]),
        ]
        .concat();
        let mut own = [1, CHECK_AUTH.len() as u8].to_vec();
        own.extend(CHECK_AUTH);
        own.extend([0, 1]);
        let with_check = [
            MAGIC.to_vec(),
            section(TYPE, &[&[2, 0x60, 1, 0x7e, 1, 0x7e], CHECK_TYPE].concat()),
            section(IMPORT, &[1, 1, b'x', 1, b'0', 0, 0]),
            section(FUNCTION, &[1, 1]),
            section(EXPORT, &own),
            section(CODE, &[1, 4, 0, 0x42, 1, 0x0b]),
        ]
        .concat();
        for signature in [6, -6, i64::MAX, i64::MIN] {
            let patched = accepting(&bare, signature as u64).unwrap();
            assert_eq!(check(&patched, signature), Some(2));
            assert_eq!(check(&patched, 5), None);
            // A contract's own check still decides about other signatures.
            let patched = accepting(&with_check, signature as u64).unwrap();
            assert_eq!(check(&patched, signature), Some(2));
            assert_eq!(check(&patched, 5), Some(1));
        }
    }

    #[test]
    fn writes_signed_numbers() {
        assert_eq!(signed_number(2), [2]);
        assert_eq!(signed_number(64), [0xc0, 0]);
        assert_eq!(signed_number(-1), [0x7f]);
        assert_eq!(signed_number(624_485), [0xe5, 0x8e, 0x26]);
        assert_eq!(signed_number(i64::MIN).len(), 10);
    }

    #[test]
    fn refuses_what_is_not_a_contract() {
        assert!(accepting(b"no", 6).is_err());
        assert!(accepting(MAGIC, 6).is_err());
        let whole = module(b"run");
        assert!(accepting(&whole[..whole.len() - 2], 6).is_err());
    }
}
