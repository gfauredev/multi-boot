//! Windows handoff: a temporary answer file.
//!
//! Windows Setup does not find its installation source after a multiboot
//! boot: Windows ignores the partition window (see docs/PLAN.md §11). So,
//! right before starting a Windows boot manager, the boot menu writes
//!
//! - `/autounattend.xml` on the data partition, which Setup (in Windows PE)
//!   finds on the removable drive and reads before it looks for its source.
//!   Its only addition is a `windowsPE` pass command that runs the helper
//!   `/multiboot/windows/mbwin-*.exe` (crate `mb-winhelper`), once per
//!   architecture: Setup skips the components of the others, and Windows PE
//!   runs programs of its own architecture only;
//! - `/multiboot/windows.txt`, telling the helper which ISO to attach (a
//!   nonce ties it to this boot, in case several sticks are plugged in).
//!
//! The helper attaches the ISO file as a virtual DVD drive (VirtDisk API),
//! where Setup then finds `sources\install.wim`. The answer file stays where
//! it is while Setup runs: Setup reads it again at its disk step (and fails
//! to apply `DiskConfiguration` if it is gone); the helper only keeps a copy
//! at [`USED_ANSWER_PATH`] for the report. Setup's later passes use the copy
//! it cached in `%WINDIR%\Panther`, which comes first in its search order.
//! The next menu start removes it (and `multiboot check --fix`). A user's own answer
//! file, `/multiboot/autounattend.xml`, is merged in: the command is added
//! to its `windowsPE` pass, everything else is kept.
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use mb_blockdev::BlockDevice;
use mb_fs::{DataFs, Error as FsError};

use crate::content::{MACHINE_AA64, MACHINE_IA32, MACHINE_X64};

/// Where Setup looks for an answer file (root of a removable drive).
pub const ANSWER_PATH: &str = "/autounattend.xml";
/// Where the helper copies the answer file Setup read: a place Setup does
/// not search (only the root of removable drives). Kept, for reference,
/// until the next Windows boot replaces it.
pub const USED_ANSWER_PATH: &str = "/multiboot/windows/autounattend.used.xml";
/// The user's own answer file, merged into the temporary one.
pub const USER_ANSWER_PATH: &str = "/multiboot/autounattend.xml";
/// What the helper reads: nonce and ISO path.
pub const NOTE_PATH: &str = "/multiboot/windows.txt";
pub const NOTE_DIR: &str = "/multiboot";
pub const NOTE_NAME: &str = "windows.txt";
/// The helpers, installed by `multiboot install`/`update`.
pub const HELPER_DIR: &str = "/multiboot/windows";

/// The helper for one architecture of Windows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Helper {
    /// Its file name in [`HELPER_DIR`].
    pub file: &'static str,
    /// The architecture's name in answer files.
    arch: &'static str,
    /// The PE machine type.
    pub machine: u16,
}

/// Every architecture Windows Setup comes for (32-bit ARM has none).
pub const HELPERS: [Helper; 3] = [
    Helper {
        file: "mbwin-x64.exe",
        arch: "amd64",
        machine: MACHINE_X64,
    },
    Helper {
        file: "mbwin-x86.exe",
        arch: "x86",
        machine: MACHINE_IA32,
    },
    Helper {
        file: "mbwin-arm64.exe",
        arch: "arm64",
        machine: MACHINE_AA64,
    },
];

impl Helper {
    /// Its path on the data partition.
    pub fn path(&self) -> String {
        format!("{HELPER_DIR}/{}", self.file)
    }
}
/// Marks answer files written by multiboot (never remove any other).
pub const MARKER: &str = "multiboot: temporary answer file";
const NOTE_MAGIC: &str = "multiboot-windows 1";

/// Windows PE drive letters searched for the helper (X: is Windows PE).
const LETTERS: &str = "C D E F G H I J K L M N O P Q R S T U V W Y Z";

fn command(helper: &Helper, nonce: u64) -> String {
    let exe = helper.path().replace('/', "\\");
    format!("cmd.exe /c for %i in ({LETTERS}) do @if exist %i:{exe} %i:{exe} {nonce:016x} %i:")
}

fn run_command(helper: &Helper, nonce: u64, order: u32) -> String {
    format!(
        "<RunSynchronousCommand wcm:action=\"add\" xmlns:wcm=\"http://schemas.microsoft.com/WMIConfig/2002/State\">\
<Order>{order}</Order>\
<Description>multiboot: attach the ISO as a DVD drive</Description>\
<Path>{}</Path>\
</RunSynchronousCommand>",
        command(helper, nonce)
    )
}

fn component(helper: &Helper, nonce: u64) -> String {
    format!(
        "<component name=\"Microsoft-Windows-Setup\" processorArchitecture=\"{}\" \
publicKeyToken=\"31bf3856ad364e35\" language=\"neutral\" versionScope=\"nonSxS\">\
<RunSynchronous>{}</RunSynchronous></component>",
        helper.arch,
        run_command(helper, nonce, 1)
    )
}

/// The components of every architecture.
fn components(nonce: u64) -> String {
    HELPERS.iter().map(|h| component(h, nonce)).collect()
}

/// The longest XML declaration accepted in a user's answer file (bytes).
const DECLARATION_MAX: usize = 1024;

/// The temporary answer file: ours alone, or the user's with our command.
pub fn answer_file(user: Option<&str>, nonce: u64) -> Result<String, &'static str> {
    let head =
        format!("<!-- {MARKER}: written for one boot, removed at the next multiboot start -->\n");
    let Some(user) = user else {
        return Ok(format!(
            "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n{head}\
<unattend xmlns=\"urn:schemas-microsoft-com:unattend\">\n\
<settings pass=\"windowsPE\">{}</settings>\n</unattend>\n",
            components(nonce)
        ));
    };
    let merged = merge(user, nonce)?;
    // Keep the XML declaration first (even if preceded by whitespace). It
    // holds no markup and is short, so that the marker stays within the
    // part `is_ours` reads.
    let trimmed = merged.trim_start();
    Ok(match trimmed.strip_prefix("<?xml") {
        Some(rest) => match rest.find("?>") {
            Some(i) if i <= DECLARATION_MAX && !rest[..i].contains(['<', '>']) => {
                format!("<?xml{}?>\n{head}{}", &rest[..i], &rest[i + 2..])
            }
            _ => return Err("malformed XML declaration"),
        },
        None => format!("{head}{merged}"),
    })
}

/// Advances past an XML comment (`<!-- ... -->`) or CDATA (`<![CDATA[...]]>`)
/// starting at `at`, returning the byte offset after it, if present.
fn skip_markup(s: &str, at: usize) -> Option<usize> {
    let rest = &s[at..];
    if rest.starts_with("<!--") {
        rest.find("-->").map(|i| at + i + 3)
    } else if rest.starts_with("<![CDATA[") {
        rest.find("]]>").map(|i| at + i + 3)
    } else {
        None
    }
}

/// Finds the end (`>`) of an XML tag starting at `start`, respecting quotes.
fn tag_end(s: &str, start: usize) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut i = start + 1;
    let mut quote = 0u8;
    while i < bytes.len() {
        let b = bytes[i];
        if quote != 0 {
            if b == quote {
                quote = 0;
            }
        } else if b == b'"' || b == b'\'' {
            quote = b;
        } else if b == b'>' {
            return Some(i + 1);
        }
        i += 1;
    }
    None
}

/// Finds the element `<tag ...>` (skipping comments/CDATA and self-closing
/// tags) from `from` whose start tag contains all `attrs` (`name="value"`):
/// returns `(start, end of start tag)`.
fn find_start(s: &str, from: usize, tag: &str, attrs: &[(&str, &str)]) -> Option<(usize, usize)> {
    let bytes = s.as_bytes();
    let mut at = from;
    while at < bytes.len() {
        let Some(rel) = s[at..].find('<') else {
            break;
        };
        let start = at + rel;
        if let Some(next) = skip_markup(s, start) {
            at = next;
            continue;
        }
        let end = tag_end(s, start)?;
        let st = &s[start..end];
        if let Some(after_name) = st.strip_prefix('<').and_then(|r| r.strip_prefix(tag))
            && after_name
                .chars()
                .next()
                .is_some_and(|c| c.is_whitespace() || c == '>')
            && !st.trim_end_matches('>').trim_end().ends_with('/')
            && attrs.iter().all(|(k, v)| has_attr(st, k, v))
        {
            return Some((start, end));
        }
        at = end;
    }
    None
}

/// Whether an XML start tag `st` has attribute `key` with value `val`.
fn has_attr(st: &str, key: &str, val: &str) -> bool {
    let bytes = st.as_bytes();
    let mut i = 1;
    // Skip tag name.
    while i < bytes.len() && !bytes[i].is_ascii_whitespace() && bytes[i] != b'>' {
        i += 1;
    }
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] == b'>' || bytes[i] == b'/' {
            break;
        }
        let name_start = i;
        while i < bytes.len()
            && !bytes[i].is_ascii_whitespace()
            && bytes[i] != b'='
            && bytes[i] != b'>'
        {
            i += 1;
        }
        let name = &st[name_start..i];
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b'=' {
            continue;
        }
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || (bytes[i] != b'"' && bytes[i] != b'\'') {
            continue;
        }
        let q = bytes[i];
        i += 1;
        let val_start = i;
        while i < bytes.len() && bytes[i] != q {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        if name == key && &st[val_start..i] == val {
            return true;
        }
        i += 1;
    }
    false
}

/// Finds `needle` outside XML comments and CDATA, starting at `from`.
fn find_close(s: &str, from: usize, needle: &str) -> Option<usize> {
    let mut at = from;
    while at < s.len() {
        let rel = s[at..].find('<')?;
        let start = at + rel;
        if let Some(next) = skip_markup(s, start) {
            at = next;
            continue;
        }
        if s[start..].starts_with(needle) {
            return Some(start);
        }
        at = start + 1;
    }
    None
}

fn merge(user: &str, nonce: u64) -> Result<String, &'static str> {
    let mut s = user.to_string();
    let mut close_unattend = None;
    let mut scan = 0;
    while let Some(pos) = find_close(&s, scan, "</unattend>") {
        close_unattend = Some(pos);
        scan = pos + 11;
    }
    let close_unattend = close_unattend.ok_or("no </unattend>")?;
    let Some((_, pe_open_end)) = find_start(&s, 0, "settings", &[("pass", "windowsPE")]) else {
        s.insert_str(
            close_unattend,
            &format!(
                "<settings pass=\"windowsPE\">{}</settings>\n",
                components(nonce)
            ),
        );
        return Ok(s);
    };
    let mut pe_close = find_close(&s, pe_open_end, "</settings>").ok_or("unclosed settings")?;
    // Every Microsoft-Windows-Setup component of the windowsPE pass.
    let mut found = [false; HELPERS.len()];
    let mut at = pe_open_end;
    while let Some((cs, ce)) =
        find_start(&s, at, "component", &[("name", "Microsoft-Windows-Setup")])
    {
        if cs >= pe_close {
            break;
        }
        // Without an architecture (or with an unknown one): the usual one.
        let arch = HELPERS
            .iter()
            .position(|h| has_attr(&s[cs..ce], "processorArchitecture", h.arch))
            .unwrap_or(0);
        found[arch] = true;
        let ours = run_command(&HELPERS[arch], nonce, 1);
        let comp_close = find_close(&s, ce, "</component>").ok_or("unclosed component")?;
        let body = &s[ce..comp_close];
        let new_body = match find_start(body, 0, "RunSynchronous", &[]) {
            Some((_, r_open_end)) => {
                let r_end = find_close(body, r_open_end, "</RunSynchronous>")
                    .ok_or("unclosed RunSynchronous")?;
                // Ours first: shift the user's orders by one.
                let inner = renumber(&body[r_open_end..r_end]);
                format!("{}{}{}{}", &body[..r_open_end], ours, inner, &body[r_end..])
            }
            None => format!("{body}<RunSynchronous>{ours}</RunSynchronous>"),
        };
        let old_len = comp_close - ce;
        let new_len = new_body.len();
        s.replace_range(ce..comp_close, &new_body);
        pe_close = pe_close + new_len - old_len;
        at = ce + new_len;
    }
    let missing: String = HELPERS
        .iter()
        .zip(found)
        .filter(|(_, found)| !found)
        .map(|(h, _)| component(h, nonce))
        .collect();
    s.insert_str(pe_close, &missing);
    Ok(s)
}

fn renumber(s: &str) -> String {
    let mut out = String::new();
    let mut rest = s;
    while let Some(i) = rest.find("<Order>") {
        let (head, tail) = rest.split_at(i + 7);
        out.push_str(head);
        let end = tail.find("</Order>").unwrap_or(0);
        match tail[..end].trim().parse::<u32>() {
            Ok(n) => out.push_str(&n.saturating_add(1).to_string()),
            Err(_) => out.push_str(&tail[..end]),
        }
        rest = &tail[end..];
    }
    out.push_str(rest);
    out
}

/// Whether an answer file was written by multiboot.
pub fn is_ours(text: &[u8]) -> bool {
    let n = text.len().min(4096);
    text[..n]
        .windows(MARKER.len())
        .any(|w| w == MARKER.as_bytes())
}

/// Whether `text` is the answer file multiboot wrote for the boot with
/// `nonce` (the one whose command started the helper).
pub fn is_answer_for(text: &[u8], nonce: u64) -> bool {
    is_ours(text)
        && core::str::from_utf8(text).is_ok_and(|t| {
            HELPERS
                .iter()
                .any(|h| t.contains(&format!("{} {nonce:016x} ", h.file)))
        })
}

/// The helper's instructions. `iso` is the image's path on the data
/// partition (`/`-separated).
pub fn note(nonce: u64, iso: &str) -> String {
    let clean: String = iso
        .chars()
        .filter(|&c| c != '\n' && c != '\r' && c != '\0')
        .map(|c| if c == '/' { '\\' } else { c })
        .collect();
    format!("{NOTE_MAGIC}\nnonce {nonce:016x}\niso {clean}\n")
}

/// Parses [`note`]: (nonce, ISO path with `\`).
pub fn parse_note(text: &str) -> Option<(u64, String)> {
    let mut lines = text.lines();
    if lines.next()?.trim() != NOTE_MAGIC {
        return None;
    }
    let mut nonce = None;
    let mut iso = None;
    for l in lines {
        let l = l.strip_suffix('\r').unwrap_or(l);
        if let Some(v) = l.strip_prefix("nonce ") {
            if nonce.is_some() {
                return None;
            }
            nonce = u64::from_str_radix(v.trim(), 16).ok();
        } else if let Some(v) = l.strip_prefix("iso ") {
            if iso.is_some() || v.contains('\0') {
                return None;
            }
            iso = Some(v.to_string());
        }
    }
    Some((nonce?, iso?))
}

fn contains_ci(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len())
        .any(|w| w.eq_ignore_ascii_case(needle))
}

fn utf16(s: &str) -> Vec<u8> {
    s.encode_utf16().flat_map(u16::to_le_bytes).collect()
}

/// Whether an EFI loader is the Windows Boot Manager (`bootmgfw.efi`, as
/// `\EFI\BOOT\BOOTX64.EFI` on Windows media): it names files of its own
/// under `\EFI\Microsoft\Boot\`. So do boot managers that find and chain
/// Windows: systemd-boot (Arch Linux media, among others) and rEFInd, which
/// are not.
pub fn is_windows_efi_loader(image: &[u8]) -> bool {
    // UTF-16LE, ASCII letters only: case-insensitive byte comparison works.
    contains_ci(image, &utf16("\\Microsoft\\Boot\\"))
        // systemd's EFI binaries carry a `#### LoaderInfo: systemd-boot
        // VERSION ####` marker (`.sdmagic`); rEFInd names itself.
        && !contains_ci(image, b"#### LoaderInfo: ")
        && !contains_ci(image, &utf16("rEFInd"))
}

/// Whether an El Torito BIOS boot image is Windows' `etfsboot.com`, which
/// loads `BOOTMGR` from the CD.
pub fn is_windows_bios_image(image: &[u8]) -> bool {
    image.windows(7).any(|w| w == b"BOOTMGR")
}

fn split(path: &str) -> (&str, &str) {
    path.rsplit_once('/').unwrap_or(("", path))
}

fn remove_if<D: BlockDevice>(
    fs: &mut DataFs<D>,
    path: &str,
    keep: impl Fn(&[u8]) -> bool,
) -> Result<bool, String> {
    match fs.lookup(path) {
        Ok(n) => {
            let data = fs
                .read_to_vec(&n)
                .map_err(|e| format!("reading {path}: {e}"))?;
            if keep(&data) {
                return Ok(false);
            }
            fs.remove(&n).map_err(|e| format!("removing {path}: {e}"))?;
            Ok(true)
        }
        Err(FsError::NotFound) => Ok(false),
        Err(e) => Err(format!("{path}: {e}")),
    }
}

/// Writes the answer file and the helper's note for booting `iso`. Returns
/// whether the user's answer file was merged in.
pub fn prepare<D: BlockDevice>(fs: &mut DataFs<D>, iso: &str, nonce: u64) -> Result<bool, String> {
    if installed_helpers(fs).is_empty() {
        return Err(format!(
            "{HELPER_DIR}/mbwin-*.exe is missing (run `multiboot update` to install it)"
        ));
    }
    if !remove_if(fs, ANSWER_PATH, |d| !is_ours(d))? && fs.lookup(ANSWER_PATH).is_ok() {
        return Err(format!(
            "{ANSWER_PATH} is not multiboot's: move it to {USER_ANSWER_PATH}, \
             where multiboot merges it into the answer file it writes"
        ));
    }
    let user = match fs.lookup(USER_ANSWER_PATH) {
        Ok(n) => {
            let b = fs
                .read_to_vec(&n)
                .map_err(|e| format!("{USER_ANSWER_PATH}: {e}"))?;
            let t = String::from_utf8(b)
                .map_err(|_| format!("{USER_ANSWER_PATH}: not UTF-8 (save it as UTF-8)"))?;
            Some(t.trim_start_matches('\u{feff}').to_string())
        }
        Err(_) => None,
    };
    let xml =
        answer_file(user.as_deref(), nonce).map_err(|e| format!("{USER_ANSWER_PATH}: {e}"))?;
    let mut root = fs.root();
    let (_, name) = split(ANSWER_PATH);
    fs.write_file(&mut root, name, xml.as_bytes())
        .map_err(|e| format!("writing {ANSWER_PATH}: {e}"))?;
    remove_if(fs, NOTE_PATH, |_| false)?;
    let mut dir = fs
        .mkdir_all(NOTE_DIR)
        .map_err(|e| format!("{NOTE_DIR}: {e}"))?;
    fs.write_file(&mut dir, NOTE_NAME, note(nonce, iso).as_bytes())
        .map_err(|e| format!("writing {NOTE_PATH}: {e}"))?;
    fs.sync().map_err(|e| format!("sync: {e}"))?;
    Ok(user.is_some())
}

/// Removes what [`prepare`] wrote (never a foreign answer file). Returns
/// the paths removed.
pub fn cleanup<D: BlockDevice>(fs: &mut DataFs<D>) -> Result<Vec<&'static str>, String> {
    let mut out = Vec::new();
    if remove_if(fs, ANSWER_PATH, |d| !is_ours(d))? {
        out.push(ANSWER_PATH);
    }
    if remove_if(fs, NOTE_PATH, |_| false)? {
        out.push(NOTE_PATH);
    }
    if !out.is_empty() {
        fs.sync().map_err(|e| format!("sync: {e}"))?;
    }
    Ok(out)
}

/// The helpers on the drive.
pub fn installed_helpers<D: BlockDevice>(fs: &mut DataFs<D>) -> Vec<Helper> {
    HELPERS
        .into_iter()
        .filter(|h| fs.lookup(&h.path()).is_ok())
        .collect()
}

/// Installs (or replaces) a helper the answer file runs.
pub fn install_helper<D: BlockDevice>(
    fs: &mut DataFs<D>,
    helper: &Helper,
    exe: &[u8],
) -> Result<(), String> {
    let mut dir = fs
        .mkdir_all(HELPER_DIR)
        .map_err(|e| format!("{HELPER_DIR}: {e}"))?;
    fs.replace_file(&mut dir, helper.file, exe)
        .map_err(|e| format!("writing {}: {e}", helper.path()))?;
    fs.sync().map_err(|e| format!("sync: {e}"))
}

/// Whether [`prepare`]'s files are present (a boot did not clean up yet).
pub fn pending<D: BlockDevice>(fs: &mut DataFs<D>) -> bool {
    fs.lookup(NOTE_PATH).is_ok()
        || fs
            .lookup(ANSWER_PATH)
            .ok()
            .and_then(|n| fs.read_to_vec(&n).ok())
            .is_some_and(|d| is_ours(&d))
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    const USER: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<unattend xmlns="urn:schemas-microsoft-com:unattend">
  <settings pass="windowsPE">
    <component name="Microsoft-Windows-International-Core-WinPE" processorArchitecture="amd64">
      <UILanguage>en-US</UILanguage>
    </component>
    <component name="Microsoft-Windows-Setup" processorArchitecture="amd64" xmlns:wcm="http://schemas.microsoft.com/WMIConfig/2002/State">
      <RunSynchronous>
        <RunSynchronousCommand wcm:action="add"><Order>1</Order><Path>a.cmd</Path></RunSynchronousCommand>
        <RunSynchronousCommand wcm:action="add"><Order>2</Order><Path>b.cmd</Path></RunSynchronousCommand>
      </RunSynchronous>
      <UserData><AcceptEula>true</AcceptEula></UserData>
    </component>
  </settings>
  <settings pass="oobeSystem"><component name="Microsoft-Windows-Setup" processorArchitecture="amd64"><X/></component></settings>
</unattend>
"#;

    #[test]
    fn standalone() {
        let a = answer_file(None, 0xabc).unwrap();
        assert!(a.starts_with("<?xml"));
        assert!(is_ours(a.as_bytes()));
        assert!(is_answer_for(a.as_bytes(), 0xabc));
        assert!(!is_answer_for(a.as_bytes(), 0xab));
        assert!(is_answer_for(
            answer_file(Some(USER), 9).unwrap().as_bytes(),
            9
        ));
        assert!(!is_answer_for(USER.as_bytes(), 9));
        assert!(a.contains("mbwin-x64.exe 0000000000000abc %i:"));
        assert!(a.contains("\\multiboot\\windows\\mbwin-x64.exe"));
        // One component per architecture, each with its own helper.
        for h in HELPERS {
            let c = a
                .split("<component ")
                .find(|c| c.contains(&format!("processorArchitecture=\"{}\"", h.arch)))
                .unwrap();
            assert!(c.contains(&format!("{} 0000000000000abc %i:", h.file)));
            assert_eq!(c.matches("<RunSynchronousCommand").count(), 1);
        }
        assert_eq!(a.matches("<component ").count(), HELPERS.len());
    }

    #[test]
    fn merged_keeps_user_settings_and_runs_first() {
        let a = answer_file(Some(USER), 7).unwrap();
        assert!(a.starts_with("<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<!-- multiboot"));
        assert!(is_ours(a.as_bytes()));
        assert!(a.contains("<UILanguage>en-US</UILanguage>"));
        assert!(a.contains("<AcceptEula>true</AcceptEula>"));
        assert!(a.contains("<Order>2</Order><Path>a.cmd</Path>"));
        assert!(a.contains("<Order>3</Order><Path>b.cmd</Path>"));
        let ours = a.find("mbwin-x64.exe").unwrap();
        assert!(ours < a.find("a.cmd").unwrap());
        // The oobeSystem component is not touched.
        assert_eq!(a.matches("mbwin-x64.exe").count(), 2); // test + run
        assert!(a.contains("<component name=\"Microsoft-Windows-Setup\" processorArchitecture=\"amd64\"><X/></component>"));
    }

    #[test]
    fn merged_without_setup_component_or_pass() {
        let no_setup = r#"<unattend><settings pass='windowsPE'><component name="Other"/></settings></unattend>"#;
        let a = answer_file(Some(no_setup), 1).unwrap();
        let pe = a.find("pass='windowsPE'").unwrap();
        assert!(a.find("Microsoft-Windows-Setup").unwrap() > pe);
        let no_pass = r#"<unattend><settings pass="specialize"></settings></unattend>"#;
        let a = answer_file(Some(no_pass), 1).unwrap();
        assert!(
            a.contains("<settings pass=\"windowsPE\"><component name=\"Microsoft-Windows-Setup\"")
        );
        assert!(answer_file(Some("garbage"), 1).is_err());
    }

    #[test]
    fn setup_component_without_run_synchronous() {
        let u = r#"<unattend><settings pass="windowsPE"><component name="Microsoft-Windows-Setup"><UserData/></component></settings></unattend>"#;
        let a = answer_file(Some(u), 2).unwrap();
        assert!(a.contains("<UserData/><RunSynchronous><RunSynchronousCommand"));
    }

    /// A user's file for several architectures: the command goes into the
    /// component of each, the missing one is added.
    #[test]
    fn merged_for_every_architecture() {
        let u = r#"<unattend><settings pass="windowsPE"><component name="Microsoft-Windows-Setup" processorArchitecture="x86"><A/></component><component name="Microsoft-Windows-Setup" processorArchitecture='arm64'><B/></component></settings></unattend>"#;
        let a = answer_file(Some(u), 3).unwrap();
        for h in HELPERS {
            assert_eq!(a.matches(h.file).count(), 2, "{}", h.file); // test + run
        }
        assert_eq!(a.matches("<component ").count(), 3);
        let at = |s: &str| a.find(s).unwrap();
        assert!(at("<A/>") < at("mbwin-x86.exe") && at("mbwin-x86.exe") < at("<B/>"));
        assert!(at("<B/>") < at("mbwin-arm64.exe") && at("mbwin-arm64.exe") < at("mbwin-x64.exe"));
    }

    #[test]
    fn declaration_keeps_the_marker_readable() {
        let body = "<unattend xmlns=\"urn:schemas-microsoft-com:unattend\"></unattend>";
        // A declaration closed only by a later one (fuzzing found it).
        let user = format!(
            "<?xml version=\"1{}{body}<?xml version=\"1.0\"?>",
            " ".repeat(5000)
        );
        assert!(answer_file(Some(&user), 7).is_err());
        let long = format!("<?xml version=\"1.0\"{}?>{body}", " ".repeat(5000));
        assert!(answer_file(Some(&long), 7).is_err());
        let ok = answer_file(Some(&format!("  <?xml version=\"1.0\"?>\n{body}")), 7).unwrap();
        assert!(ok.starts_with("<?xml version=\"1.0\"?>\n<!-- multiboot"));
        assert!(is_answer_for(ok.as_bytes(), 7));
    }

    #[test]
    fn note_roundtrip() {
        let n = note(0x1234, "/isos/Win 11.iso");
        assert_eq!(parse_note(&n), Some((0x1234, "\\isos\\Win 11.iso".into())));
        assert_eq!(parse_note("hello"), None);
    }

    fn fresh() -> DataFs<mb_blockdev::RamDevice> {
        let mut dev = mb_blockdev::RamDevice::zeroed(512, 16 * 2048);
        mb_exfat::format(&mut dev, &mb_exfat::FormatOptions::default()).unwrap();
        DataFs::open(dev).unwrap()
    }

    #[test]
    fn prepare_and_cleanup() {
        let mut fs = fresh();
        assert!(
            prepare(&mut fs, "/isos/w.iso", 5)
                .unwrap_err()
                .contains("missing")
        );
        let mut d = fs.mkdir_all(HELPER_DIR).unwrap();
        // Any architecture's will do.
        fs.write_file(&mut d, HELPERS[1].file, b"MZ").unwrap();
        assert_eq!(installed_helpers(&mut fs), [HELPERS[1]]);
        assert!(!prepare(&mut fs, "/isos/w.iso", 5).unwrap());
        assert!(pending(&mut fs));
        let n = fs.lookup(NOTE_PATH).unwrap();
        let note = String::from_utf8(fs.read_to_vec(&n).unwrap()).unwrap();
        assert_eq!(parse_note(&note), Some((5, "\\isos\\w.iso".into())));
        // Again (the previous boot did not clean up): replaced.
        let mut d = fs.mkdir_all("/multiboot").unwrap();
        fs.write_file(&mut d, "autounattend.xml", USER.as_bytes())
            .unwrap();
        assert!(prepare(&mut fs, "/isos/w.iso", 6).unwrap());
        let a = fs.lookup(ANSWER_PATH).unwrap();
        let a = String::from_utf8(fs.read_to_vec(&a).unwrap()).unwrap();
        assert!(a.contains("AcceptEula") && a.contains("0000000000000006"));
        assert_eq!(cleanup(&mut fs).unwrap(), [ANSWER_PATH, NOTE_PATH]);
        assert!(!pending(&mut fs));
        assert!(fs.lookup(USER_ANSWER_PATH).is_ok(), "the user's file stays");
        // A foreign root answer file is never touched.
        let mut root = fs.root();
        fs.write_file(&mut root, "AutoUnattend.xml", b"<unattend/>")
            .unwrap();
        assert!(
            prepare(&mut fs, "/isos/w.iso", 7)
                .unwrap_err()
                .contains("not multiboot's")
        );
        assert!(cleanup(&mut fs).unwrap().is_empty());
        assert!(fs.lookup(ANSWER_PATH).is_ok());
    }

    #[test]
    fn detection() {
        let mut efi = vec![0u8; 100];
        efi.extend(utf16("\\EFI\\Microsoft\\Boot\\BCD"));
        assert!(is_windows_efi_loader(&efi));
        assert!(!is_windows_efi_loader(b"\\EFI\\Microsoft\\Boot\\BCD"));
        // Boot managers that chain Windows are not Windows.
        let mut sdboot = efi.clone();
        sdboot.extend(b"#### LoaderInfo: systemd-boot 262.2 ####");
        assert!(!is_windows_efi_loader(&sdboot));
        let mut refind = efi.clone();
        refind.extend(utf16("rEFInd"));
        assert!(!is_windows_efi_loader(&refind));
        assert!(is_windows_bios_image(b"..BOOTMGR.."));
        assert!(!is_windows_bios_image(b"isolinux"));
    }

    #[test]
    fn is_ours_handles_multibyte_utf8_across_4096() {
        let mut bytes = vec![b' '; 4095];
        bytes.extend_from_slice("é".as_bytes());
        assert!(!is_ours(&bytes));
        let mut ours = b"<!-- multiboot: temporary answer file -->".to_vec();
        ours.resize(4095, b' ');
        ours.extend_from_slice("é".as_bytes());
        assert!(is_ours(&ours));
    }

    #[test]
    fn merge_handles_comments_and_attributed_run_synchronous() {
        let xml = concat!(
            "  <?xml version=\"1.0\"?>\n",
            "<!-- <settings pass=\"windowsPE\"></settings> -->\n",
            "<unattend>\n",
            "  <settings pass=\"windowsPE\">\n",
            "    <component name=\"Microsoft-Windows-Setup\">\n",
            "      <RunSynchronous wcm:action=\"add\">\n",
            "        <RunSynchronousCommand><Order>1</Order><Path>x.cmd</Path></RunSynchronousCommand>\n",
            "      </RunSynchronous>\n",
            "    </component>\n",
            "  </settings>\n",
            "</unattend>\n"
        );
        let merged = answer_file(Some(xml), 42).unwrap();
        assert!(merged.starts_with("<?xml version=\"1.0\"?>\n<!-- multiboot"));
        assert!(merged.contains("<Order>2</Order><Path>x.cmd</Path>"));
        assert!(merged.contains("<RunSynchronous wcm:action=\"add\"><RunSynchronousCommand"));
    }

    #[test]
    fn note_rejects_newlines_and_duplicates() {
        let n = note(1, "/a\nb.iso");
        assert_eq!(parse_note(&n), Some((1, "\\ab.iso".into())));
        assert_eq!(
            parse_note(&format!(
                "{NOTE_MAGIC}\nnonce 1\niso \\a.iso\niso \\b.iso\n"
            )),
            None
        );
        assert_eq!(
            parse_note(&format!("{NOTE_MAGIC}\nnonce 1\nnonce 2\niso \\a.iso\n")),
            None
        );
        assert_eq!(
            parse_note(&format!("{NOTE_MAGIC}\r\nnonce 1\r\niso \\a.iso\r\n")),
            Some((1, "\\a.iso".into()))
        );
    }
}
