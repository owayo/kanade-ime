use super::*;
use windows::core::BSTR;

pub const INPUT: GUID = GUID::from_u128(0x4807f46d_d513_49a1_b9d7_bdd864243d46);
pub const TARGET: GUID = GUID::from_u128(0x7175b275_8f40_4ad6_8a6b_ef6c9bcee97b);
const ATTRIBUTES: &[GUID] = &[INPUT, TARGET];

pub(super) fn apply(
    shared: &Shared,
    context: &ITfContext,
    cookie: u32,
    range: &ITfRange,
    preedit: &Preedit,
) -> Result<()> {
    let input = shared.attribute.get();
    let target = shared.target_attribute.get();
    if input == 0 || shared.composition_was_terminated() {
        return Ok(());
    }
    unsafe {
        let property = context.GetProperty(&GUID_PROP_ATTRIBUTE)?;
        let input = VARIANT::from(input as i32);
        if target == 0 || !preedit.segments.iter().any(|s| s.focused) {
            return property.SetValue(cookie, range, &input);
        }
        let target = VARIANT::from(target as i32);
        let span = range.Clone()?;
        span.Collapse(cookie, TF_ANCHOR_START)?;
        for segment in &preedit.segments {
            // Use the spelling just written, including both units of a surrogate
            // pair. Never extend a display property past the host's actual mark.
            let length = ipc::utf16_len(&segment.value) as i32;
            if length == 0 {
                continue;
            }
            let mut moved = 0;
            span.ShiftEnd(cookie, length, &mut moved, std::ptr::null())?;
            if moved != length
                || span.CompareEnd(cookie, range, TF_ANCHOR_END)? > 0
                || shared.composition_was_terminated()
            {
                break;
            }
            let value = if segment.focused { &target } else { &input };
            let _ = property.SetValue(cookie, &span, value);
            span.Collapse(cookie, TF_ANCHOR_END)?;
        }
    }
    Ok(())
}

#[implement(ITfDisplayAttributeInfo)]
pub struct Attribute {
    guid: GUID,
    _guard: ModuleGuard,
}
impl Attribute {
    pub fn lookup(guid: GUID) -> Result<ITfDisplayAttributeInfo> {
        if !ATTRIBUTES.contains(&guid) {
            return Err(E_INVALIDARG.into());
        }
        Ok(Self {
            guid,
            _guard: ModuleGuard::new(),
        }
        .into())
    }
}
impl ITfDisplayAttributeInfo_Impl for Attribute_Impl {
    fn GetGUID(&self) -> Result<GUID> {
        guarded(|| Ok(self.guid))
    }
    fn GetDescription(&self) -> Result<BSTR> {
        guarded(|| {
            Ok(if self.guid == TARGET {
                "Kanade conversion target"
            } else {
                "Kanade composition"
            }
            .into())
        })
    }
    fn GetAttributeInfo(&self, out: *mut TF_DISPLAYATTRIBUTE) -> Result<()> {
        guarded(|| {
            if out.is_null() {
                return Err(E_POINTER.into());
            }
            let target = self.guid == TARGET;
            unsafe {
                *out = TF_DISPLAYATTRIBUTE {
                    lsStyle: TF_LS_SOLID,
                    fBoldLine: target.into(),
                    bAttr: if target {
                        TF_ATTR_TARGET_CONVERTED
                    } else {
                        TF_ATTR_INPUT
                    },
                    ..Default::default()
                };
            }
            Ok(())
        })
    }
    fn SetAttributeInfo(&self, _: *const TF_DISPLAYATTRIBUTE) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn Reset(&self) -> Result<()> {
        Ok(())
    }
}
#[implement(IEnumTfDisplayAttributeInfo)]
pub struct Enumerator {
    remaining: Cell<&'static [GUID]>,
    _guard: ModuleGuard,
}
impl Enumerator {
    pub fn new() -> Self {
        Self {
            remaining: Cell::new(ATTRIBUTES),
            _guard: ModuleGuard::new(),
        }
    }

    fn take(&self, count: u32) -> &'static [GUID] {
        let remaining = self.remaining.get();
        let (items, rest) = remaining.split_at(remaining.len().min(count as usize));
        self.remaining.set(rest);
        items
    }
}
impl IEnumTfDisplayAttributeInfo_Impl for Enumerator_Impl {
    fn Clone(&self) -> Result<IEnumTfDisplayAttributeInfo> {
        guarded(|| {
            Ok(Enumerator {
                remaining: self.remaining.clone(),
                _guard: ModuleGuard::new(),
            }
            .into())
        })
    }
    fn Next(
        &self,
        count: u32,
        out: *mut Option<ITfDisplayAttributeInfo>,
        fetched: *mut u32,
    ) -> Result<()> {
        guarded(|| {
            if out.is_null() || (fetched.is_null() && count != 1) {
                return Err(E_POINTER.into());
            }
            let items = self.take(count);
            for (index, &guid) in items.iter().enumerate() {
                unsafe { out.add(index).write(Some(Attribute::lookup(guid)?)) };
            }
            if !fetched.is_null() {
                unsafe { *fetched = items.len() as u32 };
            }
            if items.len() == count as usize {
                Ok(())
            } else {
                Err(Error::from_hresult(S_FALSE))
            }
        })
    }
    fn Reset(&self) -> Result<()> {
        guarded(|| {
            self.remaining.set(ATTRIBUTES);
            Ok(())
        })
    }
    fn Skip(&self, count: u32) -> Result<()> {
        guarded(|| {
            if self.take(count).len() == count as usize {
                Ok(())
            } else {
                Err(Error::from_hresult(S_FALSE))
            }
        })
    }
}
