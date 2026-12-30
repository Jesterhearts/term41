use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::Arc;
use std::sync::OnceLock;

use crate::C1Mode;
use crate::conformance;
use crate::hex;
use crate::parser::BorrowedParams;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalFunctionKeyControl {
    Local,
    SendSequence,
    Disabled,
}

impl LocalFunctionKeyControl {
    fn from_param(param: u16) -> Option<Self> {
        match param {
            0 => Some(Self::SendSequence),
            1 => Some(Self::Local),
            2 => Some(Self::SendSequence),
            3 => Some(Self::Disabled),
            _ => None,
        }
    }

    fn report_param(self) -> u16 {
        match self {
            Self::Local => 1,
            Self::SendSequence => 2,
            Self::Disabled => 3,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalFunctionControl {
    Enabled,
    Disabled,
}

impl LocalFunctionControl {
    fn from_param(param: u16) -> Option<Self> {
        match param {
            0 | 1 => Some(Self::Enabled),
            2 => Some(Self::Disabled),
            _ => None,
        }
    }

    fn report_param(self) -> u16 {
        match self {
            Self::Enabled => 1,
            Self::Disabled => 2,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModifierKeyControl {
    Modifier,
    Report,
    Disabled,
}

impl ModifierKeyControl {
    fn from_param(param: u16) -> Option<Self> {
        match param {
            0 | 1 => Some(Self::Modifier),
            2 => Some(Self::Report),
            3 => Some(Self::Disabled),
            _ => None,
        }
    }

    fn report_param(self) -> u16 {
        match self {
            Self::Modifier => 1,
            Self::Report => 2,
            Self::Disabled => 3,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecModifierKey {
    LeftShift,
    Ctrl,
    LeftAltFunction,
}

impl DecModifierKey {
    pub(crate) fn selector(self) -> u16 {
        match self {
            Self::LeftShift => 1,
            Self::Ctrl => 4,
            Self::LeftAltFunction => 5,
        }
    }
}

pub(crate) fn empty_definitions() -> Arc<BTreeMap<u16, Vec<u8>>> {
    static EMPTY: OnceLock<Arc<BTreeMap<u16, Vec<u8>>>> = OnceLock::new();
    Arc::clone(EMPTY.get_or_init(|| Arc::new(BTreeMap::new())))
}

#[derive(Debug)]
pub struct UdkState {
    definitions: Arc<BTreeMap<u16, Vec<u8>>>,
    used_bytes: usize,
    locked: bool,
    local_functions: [LocalFunctionControl; 3],
    local_function_keys: [LocalFunctionKeyControl; 4],
    modifier_keys: [ModifierKeyControl; 8],
}

impl Default for UdkState {
    fn default() -> Self {
        Self {
            definitions: empty_definitions(),
            used_bytes: 0,
            locked: false,
            local_functions: [LocalFunctionControl::Enabled; 3],
            local_function_keys: [LocalFunctionKeyControl::SendSequence; 4],
            modifier_keys: [ModifierKeyControl::Modifier; 8],
        }
    }
}

impl UdkState {
    pub fn clear(&mut self) {
        *self = Self::default();
    }

    pub fn define(
        &mut self,
        params: vtepp::Params,
        payload: &[u8],
        max_storage_bytes: usize,
    ) {
        if self.locked {
            return;
        }

        let clear = params.group_first(0).unwrap_or(0);
        let lock = params.group_first(1).unwrap_or(0);

        if !matches!(clear, 0 | 1) || !matches!(lock, 0 | 1) {
            return;
        }
        if clear == 0 {
            self.definitions = empty_definitions();
            self.used_bytes = 0;
        }

        for part in payload.split(|byte| *byte == b';') {
            if part.is_empty() {
                continue;
            }
            let Some((selector, definition)) = parse_definition(part) else {
                break;
            };
            if !self.set_definition(selector, definition, max_storage_bytes) {
                break;
            }
        }

        self.locked = lock == 0;
    }

    pub fn definition(
        &self,
        selector: u16,
    ) -> Option<&[u8]> {
        self.definitions.get(&selector).map(Vec::as_slice)
    }

    pub(crate) fn definitions(&self) -> &Arc<BTreeMap<u16, Vec<u8>>> {
        &self.definitions
    }

    pub(crate) fn local_function_keys(&self) -> [LocalFunctionKeyControl; 4] {
        self.local_function_keys
    }

    pub(crate) fn modifier_keys(&self) -> [ModifierKeyControl; 8] {
        self.modifier_keys
    }

    pub fn locked(&self) -> bool {
        self.locked
    }

    pub fn programmed_selectors(&self) -> Vec<u16> {
        self.definitions.keys().copied().collect()
    }

    pub(crate) fn set_local_functions(
        &mut self,
        params: BorrowedParams<'_>,
    ) {
        apply_control_table(
            &mut self.local_functions,
            params,
            LocalFunctionControl::from_param,
        );
    }

    pub(crate) fn set_local_function_keys(
        &mut self,
        params: BorrowedParams<'_>,
    ) {
        apply_control_table(
            &mut self.local_function_keys,
            params,
            LocalFunctionKeyControl::from_param,
        );
    }

    pub fn local_function_key(
        &self,
        selector: u16,
    ) -> Option<LocalFunctionKeyControl> {
        selector
            .checked_sub(1)
            .and_then(|idx| self.local_function_keys.get(idx as usize))
            .copied()
    }

    pub(crate) fn set_modifier_keys(
        &mut self,
        params: BorrowedParams<'_>,
    ) {
        apply_control_table(
            &mut self.modifier_keys,
            params,
            ModifierKeyControl::from_param,
        );
    }

    pub fn modifier_key(
        &self,
        key: DecModifierKey,
    ) -> ModifierKeyControl {
        let idx = key.selector().saturating_sub(1) as usize;
        self.modifier_keys
            .get(idx)
            .copied()
            .unwrap_or(ModifierKeyControl::Modifier)
    }

    pub fn report_local_functions(&self) -> String {
        format_control_table(&self.local_functions, LocalFunctionControl::report_param)
    }

    pub fn report_local_function_keys(&self) -> String {
        format_control_table(
            &self.local_function_keys,
            LocalFunctionKeyControl::report_param,
        )
    }

    pub fn report_modifier_keys(&self) -> String {
        format_control_table(&self.modifier_keys, ModifierKeyControl::report_param)
    }

    fn set_definition(
        &mut self,
        selector: u16,
        definition: Vec<u8>,
        max_storage_bytes: usize,
    ) -> bool {
        if vte_mode41::udk_selector_label(selector).is_none() {
            return true;
        }
        let previous = self.definitions.get(&selector);
        let previous_len = previous.map_or(0, Vec::len);
        let projected = self
            .used_bytes
            .saturating_sub(previous_len)
            .saturating_add(definition.len());
        if projected > max_storage_bytes {
            return false;
        }
        if definition.is_empty() {
            if previous.is_none() {
                return true;
            }
            self.used_bytes = projected;
            Arc::make_mut(&mut self.definitions).remove(&selector);
        } else {
            if previous.map(Vec::as_slice) == Some(definition.as_slice()) {
                return true;
            }
            self.used_bytes = projected;
            Arc::make_mut(&mut self.definitions).insert(selector, definition);
        }
        true
    }
}

pub fn write_modifier_report(
    out: &mut Vec<u8>,
    c1_mode: C1Mode,
    key: DecModifierKey,
    pressed: bool,
) {
    let selector = key.selector();
    let state = u8::from(pressed);
    conformance::write_apc(out, c1_mode, format_args!(":{selector:03}{state}"));
}

fn apply_control_table<T: Copy, const N: usize>(
    table: &mut [T; N],
    params: BorrowedParams<'_>,
    from_param: fn(u16) -> Option<T>,
) {
    for pair in 0..params.len() / 2 {
        let Some(selector) = params.group_first(pair * 2) else {
            continue;
        };
        let Some(control) = params.group_first(pair * 2 + 1).and_then(from_param) else {
            continue;
        };
        if selector == 0 {
            table.fill(control);
        } else if let Some(slot) = table.get_mut(usize::from(selector - 1)) {
            *slot = control;
        }
    }
}

fn format_control_table<T: Copy>(
    table: &[T],
    report_param: fn(T) -> u16,
) -> String {
    let mut report = String::with_capacity(table.len() * 4);
    for (index, &control) in table.iter().enumerate() {
        if index != 0 {
            report.push(';');
        }
        write!(report, "{};{}", index + 1, report_param(control)).expect("writing to a String");
    }
    report
}

fn parse_definition(part: &[u8]) -> Option<(u16, Vec<u8>)> {
    let split = part.iter().position(|byte| *byte == b'/')?;
    let selector = std::str::from_utf8(&part[..split])
        .ok()?
        .parse::<u16>()
        .ok()?;
    let value = hex::decode(&part[split + 1..])?;
    Some((selector, value))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn params(groups: &[&[u16]]) -> vtepp::Params {
        let mut parser = vtepp::Parser::new();
        let mut bytes = b"\x1bP".to_vec();
        for (idx, group) in groups.iter().enumerate() {
            if idx > 0 {
                bytes.push(b';');
            }
            for (sub_idx, param) in group.iter().enumerate() {
                if sub_idx > 0 {
                    bytes.push(b':');
                }
                bytes.extend_from_slice(param.to_string().as_bytes());
            }
        }
        bytes.extend_from_slice(b"|17/41\x1b\\");
        let mut actions = parser.parse(&bytes);
        match actions.next_action().expect("hook") {
            vtepp::Action::Hook { params, .. } => *params,
            other => panic!("unexpected action {other:?}"),
        }
    }

    #[test]
    fn decudk_defines_hex_payload() {
        let mut state = UdkState::default();
        state.define(params(&[&[0], &[1]]), b"17/414243", 1024);
        assert_eq!(state.definition(17), Some(&b"ABC"[..]));
    }

    #[test]
    fn decudk_clear_one_replaces_only_target_key() {
        let mut state = UdkState::default();
        state.define(params(&[&[0], &[1]]), b"17/41;18/42", 1024);
        state.define(params(&[&[1], &[1]]), b"17/43", 1024);
        assert_eq!(state.definition(17), Some(&b"C"[..]));
        assert_eq!(state.definition(18), Some(&b"B"[..]));
    }

    #[test]
    fn decudk_rejected_replacement_keeps_previous_definition() {
        let mut state = UdkState::default();
        let keep_unlocked = params(&[&[1], &[1]]);
        state.define(keep_unlocked, b"17/41", 1);
        state.define(keep_unlocked, b"17/4243", 1);
        assert_eq!(state.definition(17), Some(&b"A"[..]));

        state.define(keep_unlocked, b"17/44", 1);
        assert_eq!(state.definition(17), Some(&b"D"[..]));
    }

    #[test]
    fn locked_decudk_rejects_future_definitions() {
        let mut state = UdkState::default();
        state.define(params(&[&[0], &[0]]), b"17/41", 1024);
        state.define(params(&[&[1], &[1]]), b"17/42", 1024);
        assert_eq!(state.definition(17), Some(&b"A"[..]));
    }

    #[test]
    fn modifier_report_uses_dec_apc_shape() {
        let mut out = Vec::new();
        write_modifier_report(&mut out, C1Mode::SevenBit, DecModifierKey::Ctrl, true);
        assert_eq!(out, b"\x1b_:0041\x1b\\");
    }
}
