use crate::TerminalEffects;
use crate::control::ControlState;
use crate::dispatch::PendingApplication;
use crate::metadata::TitleTarget;
use crate::parser::DecExtension;
use crate::parser::status;

pub(super) fn apply(
    state: ControlState<'_>,
    action: DecExtension<'_>,
    effects: &mut TerminalEffects,
) -> PendingApplication {
    let screen = &mut *state.screens.active;
    let stash = &mut *state.screens.stash;
    let modes = &mut *state.modes;
    let dec_color = &mut *state.colors.dec;
    let macros_enabled = state.protocol.macro_feature_enabled();
    let feature_permissions = &state.protocol.feature_permissions;
    let udks = &mut state.protocol.udks;
    let pending_output = &mut effects.host_bytes;
    let crate::metadata::TerminalMetadata {
        title_stack,
        current_title,
        icon_title,
        icon_title_stack,
        ..
    } = state.metadata;
    match action {
        DecExtension::PushTitle(target) => {
            if target != TitleTarget::Icon && title_stack.len() < 16 {
                title_stack.push(current_title.clone());
            }
            if target != TitleTarget::Window && icon_title_stack.len() < 16 {
                icon_title_stack.push(icon_title.clone());
            }
        }
        DecExtension::PopTitle(target) => {
            if target != TitleTarget::Icon
                && let Some(title) = title_stack.pop()
            {
                *current_title = title;
            }
            if target != TitleTarget::Window
                && let Some(title) = icon_title_stack.pop()
            {
                *icon_title = title;
            }
        }
        DecExtension::ColorStack(action) => {
            crate::dynamic_color::apply_stack(action, state, effects)
        }
        DecExtension::InvokeMacro(id) => {
            if macros_enabled {
                return PendingApplication::Macro(id);
            }
        }
        DecExtension::AssignDecColor { item, fg, bg } => {
            crate::dynamic_color::assign_dec_color(state.colors, [screen, stash], (item, fg, bg));
        }
        DecExtension::AssignDecAlternateTextColor { item, fg, bg } => {
            crate::dec_assign_alternate_text_color(
                std::sync::Arc::make_mut(dec_color),
                item,
                fg,
                bg,
            );
        }
        DecExtension::SelectDecLookupTable(selection) => {
            crate::dec_select_lookup_table(std::sync::Arc::make_mut(dec_color), selection);
        }
        DecExtension::Locator(command) => crate::locator::apply(
            modes,
            command,
            crate::report::current_page_number(screen),
            pending_output,
        ),
        DecExtension::SelectActiveDisplay { mode } => status::select_display(screen, mode),
        DecExtension::ChecksumFlags(flags) => {
            if feature_permissions.screen_checksums {
                modes.checksum_flags = flags;
            }
        }
        DecExtension::SetAttrChangeExtent { extent } => {
            screen.attr_change_extent = extent;
        }
        DecExtension::SetCharacterProtection { mode } => {
            status::set_character_protection(screen, mode)
        }
        DecExtension::SetLocalFunctions { params } => {
            if feature_permissions.udks.allow() {
                udks.set_local_functions(params);
            }
        }
        DecExtension::SetLocalFunctionKeys { params } => {
            if feature_permissions.udks.allow() {
                udks.set_local_function_keys(params);
            }
        }
        DecExtension::SetModifierKeyReporting { params } => {
            if feature_permissions.udks.allow() {
                udks.set_modifier_keys(params);
            }
        }
    }
    PendingApplication::None
}
