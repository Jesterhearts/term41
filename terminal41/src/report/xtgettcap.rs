use config41::FeaturePermissions;
use config41::PermissionPolicy;
use vte_mode41::C1Mode;

use crate::conformance;
use crate::hex;

pub(crate) fn handle_xtgettcap(
    payload: &[u8],
    c1_mode: C1Mode,
    feature_permissions: &FeaturePermissions,
    output: &mut Vec<u8>,
) {
    // Some clients parse just one capability per DCS.
    let mut requested = false;
    let start = output.len();
    for encoded_name in payload
        .split(|&b| b == b';')
        .filter(|part| !part.is_empty())
    {
        requested = true;
        let Some(name) = hex::decode(encoded_name).and_then(|bytes| String::from_utf8(bytes).ok())
        else {
            continue;
        };
        let key = modified_key_capability(&name);
        let Some(value) = key
            .as_deref()
            .map(str::as_bytes)
            .or_else(|| xtgettcap_value(&name, feature_permissions))
        else {
            continue;
        };

        conformance::push_dcs_prefix(output, c1_mode);
        output.extend_from_slice(b"1+r");
        output.extend_from_slice(encoded_name);
        // Boolean terminfo capabilities have a name only.
        if !value.is_empty() {
            output.push(b'=');
            output.extend_from_slice(hex::encode(value).as_bytes());
        }
        conformance::push_st(output, c1_mode);
    }

    if requested && output.len() == start {
        write_xtgettcap_failure(output, c1_mode);
    }
}

fn modified_key_capability(name: &str) -> Option<String> {
    // Extended function key names describe modified F1-F12, independent
    // of the number of physical function keys on the keyboard.
    if let Some(number) = name.strip_prefix("kf") {
        if number.len() != 2 || !number.as_bytes()[0].is_ascii_digit() {
            return None;
        }
        let number = number.parse::<usize>().ok()?;
        if !(13..=63).contains(&number) {
            return None;
        }
        let modifier = [2, 5, 6, 3, 4][(number - 13) / 12];
        let key = (number - 1) % 12;
        return Some(if key < 4 {
            let letter = ['P', 'Q', 'R', 'S'][key];
            format!("\x1b[1;{modifier}{letter}")
        } else {
            let code = [15, 17, 18, 19, 20, 21, 23, 24][key - 4];
            format!("\x1b[{code};{modifier}~")
        });
    }
    let (base, modifier) = match name.as_bytes().last()? {
        n @ b'3'..=b'7' => (&name[..name.len() - 1], n - b'0'),
        _ => (name, 2),
    };
    let (code, letter) = match base {
        "kUP" => (1, 'A'),
        "kDN" => (1, 'B'),
        "kRIT" => (1, 'C'),
        "kLFT" => (1, 'D'),
        "kEND" => (1, 'F'),
        "kHOM" => (1, 'H'),
        "kIC" => (2, '~'),
        "kDC" => (3, '~'),
        "kPRV" => (5, '~'),
        "kNXT" => (6, '~'),
        _ => return None,
    };
    Some(format!("\x1b[{code};{modifier}{letter}"))
}

fn xtgettcap_value(
    name: &str,
    feature_permissions: &FeaturePermissions,
) -> Option<&'static [u8]> {
    if name == "Ms" {
        return (feature_permissions.clipboard.write != PermissionPolicy::Deny)
            .then_some(b"\x1b]52;%p1%s;%p2%s\x07" as &[u8]);
    }

    match name {
        "am" | "bce" | "ccc" | "hs" | "km" | "mir" | "msgr" | "npc" | "xenl"
        | "AX" | "Tc" | "Su" | "XT" | "fullkbd" => Some(b""),
        "it" => Some(b"8"),
        "pairs" => Some(b"32767"),
        "cols" => Some(b"80"),
        "lines" => Some(b"24"),
        "Cs" => Some(b"\x1b]12;%p1%s\x07"),
        "Cr" => Some(b"\x1b]112\x07"),
        "is2" | "rs2" => Some(b"\x1b[!p\x1b[?3;4l\x1b[4l\x1b>"),
        "Sync" => Some(b"\x1b[?2026%?%p1%{1}%=%th%el%;"),
        "BE" => Some(b"\x1b[?2004h"),
        "BD" => Some(b"\x1b[?2004l"),
        "PS" => Some(b"\x1b[200~"),
        "PE" => Some(b"\x1b[201~"),
        "fe" => Some(b"\x1b[?1004h"),
        "fd" => Some(b"\x1b[?1004l"),
        "kxIN" => Some(b"\x1b[I"),
        "kxOUT" => Some(b"\x1b[O"),
        "kmous" => Some(b"\x1b[<"),
        "XM" => Some(b"\x1b[?1006;1000%?%p1%th%el%;"),
        "xm" => Some(b"\x1b[<%i%p3%d;%p1%d;%p2%d%?%p4%tM%em%;"),
        "RV" => Some(b"\x1b[>c"),
        "rv" => Some(b"\x1b\\[>[0-9]+;[0-9]+;[0-9]+c"),
        "XR" => Some(b"\x1b[>0q"),
        "xr" => Some(b"\x1bP>\\|[ -~]+\x1b\\\\"),
        "Enmg" => Some(b"\x1b[?69h"),
        "Dsmg" => Some(b"\x1b[?69l"),
        "Clmg" => Some(b"\x1b[s"),
        "Cmg" => Some(b"\x1b[%i%p1%d;%p2%ds"),
        "clear" => Some(b"\x1b[H\x1b[2J"),
        "E3" => Some(b"\x1b[3J"),
        "bel" | "fsl" => Some(b"\x07"),
        "flash" => Some(b"\x1b[?5h$<100/>\x1b[?5l"),
        "tsl" => Some(b"\x1b]2;"),
        "dsl" => Some(b"\x1b]2;\x07"),
        "cr" => Some(b"\r"),
        "ht" => Some(b"\t"),
        "hts" => Some(b"\x1bH"),
        "tbc" => Some(b"\x1b[3g"),
        "cbt" => Some(b"\x1b[Z"),
        "civis" => Some(b"\x1b[?25l"),
        "cnorm" => Some(b"\x1b[?12l\x1b[?25h"),
        "cvvis" => Some(b"\x1b[?12;25h"),
        "csr" => Some(b"\x1b[%i%p1%d;%p2%dr"),
        "cup" => Some(b"\x1b[%i%p1%d;%p2%dH"),
        "home" => Some(b"\x1b[H"),
        "hpa" => Some(b"\x1b[%i%p1%dG"),
        "vpa" => Some(b"\x1b[%i%p1%dd"),
        "cub" => Some(b"\x1b[%p1%dD"),
        "cub1" => Some(b"\x08"),
        "cud" => Some(b"\x1b[%p1%dB"),
        "cud1" | "ind" => Some(b"\n"),
        "cuf" => Some(b"\x1b[%p1%dC"),
        "cuf1" => Some(b"\x1b[C"),
        "cuu" => Some(b"\x1b[%p1%dA"),
        "cuu1" => Some(b"\x1b[A"),
        "sc" => Some(b"\x1b7"),
        "rc" => Some(b"\x1b8"),
        "ri" => Some(b"\x1bM"),
        "indn" => Some(b"\x1b[%p1%dS"),
        "rin" => Some(b"\x1b[%p1%dT"),
        "dch" => Some(b"\x1b[%p1%dP"),
        "dch1" => Some(b"\x1b[P"),
        "ich" => Some(b"\x1b[%p1%d@"),
        "ich1" => Some(b"\x1b[@"),
        "dl" => Some(b"\x1b[%p1%dM"),
        "dl1" => Some(b"\x1b[M"),
        "il" => Some(b"\x1b[%p1%dL"),
        "il1" => Some(b"\x1b[L"),
        "ech" => Some(b"\x1b[%p1%dX"),
        "ed" => Some(b"\x1b[J"),
        "el" => Some(b"\x1b[K"),
        "el1" => Some(b"\x1b[1K"),
        "rep" => Some(b"%p1%c%?%p2%{1}%>%t\x1b[%p2%{1}%-%db%;"),
        "smcup" => Some(b"\x1b[?1049h"),
        "rmcup" => Some(b"\x1b[?1049l"),
        "smkx" => Some(b"\x1b[?1h\x1b="),
        "rmkx" => Some(b"\x1b[?1l\x1b>"),
        "smam" => Some(b"\x1b[?7h"),
        "rmam" => Some(b"\x1b[?7l"),
        "smir" => Some(b"\x1b[4h"),
        "rmir" => Some(b"\x1b[4l"),
        "smacs" => Some(b"\x1b(0"),
        "rmacs" => Some(b"\x1b(B"),
        "acsc" => Some(b"++,,--..00``aaffgghhiijjkkllmmnnooppqqrrssttuuvvwwxxyyzz{{||}}~~"),
        "rs1" => Some(b"\x1bc"),
        "u6" => Some(b"\x1b[%i%d;%dR"),
        "u7" => Some(b"\x1b[6n"),
        "u8" => Some(b"\x1b[?%[;0123456789]c"),
        "u9" => Some(b"\x1b[c"),
        "bold" => Some(b"\x1b[1m"),
        "dim" => Some(b"\x1b[2m"),
        "sitm" => Some(b"\x1b[3m"),
        "ritm" => Some(b"\x1b[23m"),
        "smul" => Some(b"\x1b[4m"),
        "rmul" => Some(b"\x1b[24m"),
        "blink" => Some(b"\x1b[5m"),
        "smso" | "rev" => Some(b"\x1b[7m"),
        "rmso" => Some(b"\x1b[27m"),
        "invis" => Some(b"\x1b[8m"),
        "smxx" => Some(b"\x1b[9m"),
        "rmxx" => Some(b"\x1b[29m"),
        "Smol" => Some(b"\x1b[53m"),
        "Rmol" => Some(b"\x1b[55m"),
        "sgr0" => Some(b"\x1b(B\x1b[m"),
        "sgr" => Some(b"%?%p9%t\x1b(0%e\x1b(B%;\x1b[0%?%p6%t;1%;%?%p5%t;2%;%?%p2%t;4%;%?%p1%p3%|%t;7%;%?%p4%t;5%;%?%p7%t;8%;m"),
        "op" => Some(b"\x1b[39;49m"),
        "oc" => Some(b"\x1b]104\x07"),
        "initc" => Some(b"\x1b]4;%p1%d;rgb:%p2%{255}%*%{1000}%/%02X/%p3%{255}%*%{1000}%/%02X/%p4%{255}%*%{1000}%/%02X\x07"),
        "setaf" => Some(b"\x1b[38;5;%p1%dm"),
        "setab" => Some(b"\x1b[48;5;%p1%dm"),
        "kbs" => Some(b"\x7f"),
        "kent" => Some(b"\x1bOM"),
        "kind" => Some(b"\x1b[1;2B"),
        "kri" => Some(b"\x1b[1;2A"),
        "Co" | "colors" => Some(b"256"),
        "TN" | "name" => Some(b"xterm-256color"),
        "RGB" => Some(b"8"),
        "Ss" => Some(b"\x1b[%p1%d q"),
        "Se" => Some(b"\x1b[ q"),
        "Smulx" => Some(b"\x1b[4:%p1%dm"),
        "Setulc" => Some(b"\x1b[58:2::%p1%{65536}%/%d:%p1%{256}%/%{256}%m%d:%p1%{256}%m%dm"),
        "setrgbf" => Some(b"\x1b[38:2:%p1%d:%p2%d:%p3%dm"),
        "setrgbb" => Some(b"\x1b[48:2:%p1%d:%p2%d:%p3%dm"),
        "kcuu1" | "ku" => Some(b"\x1bOA"),
        "kcud1" | "kd" => Some(b"\x1bOB"),
        "kcuf1" | "kr" => Some(b"\x1bOC"),
        "kcub1" | "kl" => Some(b"\x1bOD"),
        "khome" | "kh" => Some(b"\x1bOH"),
        "kend" | "@7" => Some(b"\x1bOF"),
        "kich1" | "kI" => Some(b"\x1b[2~"),
        "kdch1" | "kD" => Some(b"\x1b[3~"),
        "kpp" | "kP" => Some(b"\x1b[5~"),
        "knp" | "kN" => Some(b"\x1b[6~"),
        "kcbt" | "kB" => Some(b"\x1b[Z"),
        "kf1" | "k1" => Some(b"\x1bOP"),
        "kf2" | "k2" => Some(b"\x1bOQ"),
        "kf3" | "k3" => Some(b"\x1bOR"),
        "kf4" | "k4" => Some(b"\x1bOS"),
        "kf5" | "k5" => Some(b"\x1b[15~"),
        "kf6" | "k6" => Some(b"\x1b[17~"),
        "kf7" | "k7" => Some(b"\x1b[18~"),
        "kf8" | "k8" => Some(b"\x1b[19~"),
        "kf9" | "k9" => Some(b"\x1b[20~"),
        "kf10" | "k;" => Some(b"\x1b[21~"),
        "kf11" => Some(b"\x1b[23~"),
        "kf12" => Some(b"\x1b[24~"),
        _ => None,
    }
}

fn write_xtgettcap_failure(
    output: &mut Vec<u8>,
    c1_mode: C1Mode,
) {
    conformance::push_dcs_prefix(output, c1_mode);
    output.extend_from_slice(b"0+r");
    conformance::push_st(output, c1_mode);
}
