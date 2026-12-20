//! Same VT exchange on native and browser startup.
pub const INPUT: &[u8] = b"\x1b[1;38;2;255;92;47mterm41\x1b[0m\x1b[6n";
pub const REPLY: &[u8] = b"\x1b[1;7R";
pub fn matches(
    snapshot: &terminal41::TermSnapshot,
    reply: &[u8],
) -> bool {
    let Some(row) = snapshot.rows.first() else {
        return false;
    };
    reply == REPLY
        && row
            .cells
            .get(..6)
            .is_some_and(|cells| cells.concat() == "term41")
        && row.attrs[0].contains(font41::attrs::CellAttrs::BOLD)
        && row.fg[0].into_components() == (255, 92, 47)
}
