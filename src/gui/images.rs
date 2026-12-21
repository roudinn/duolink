//! Save the original attachment without decoding or re-encoding it.
use std::path::Path;

use anyhow::{Context, Result, ensure};
use windows::{
    Win32::{
        Foundation::{ERROR_CANCELLED, HWND},
        System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, CoTaskMemFree},
        UI::Shell::{
            Common::COMDLG_FILTERSPEC, FOS_FORCEFILESYSTEM, FOS_NODEREFERENCELINKS,
            FOS_OVERWRITEPROMPT, FOS_PATHMUSTEXIST, FOS_STRICTFILETYPES, FileSaveDialog,
            IFileSaveDialog, SIGDN_FILESYSPATH,
        },
    },
    core::{HRESULT, HSTRING, PCWSTR},
};
use wry::{WebView, WebViewExtWindows};

pub(super) fn content_type(file: &str) -> Option<&'static str> {
    match Path::new(file)
        .extension()?
        .to_str()?
        .to_ascii_lowercase()
        .as_str()
    {
        "png" => Some("image/png"),
        "jpg" | "jpeg" | "jfif" | "jpe" => Some("image/jpeg"),
        "webp" => Some("image/webp"),
        "gif" => Some("image/gif"),
        "avif" => Some("image/avif"),
        "bmp" => Some("image/bmp"),
        _ => None,
    }
}

// The peer supplies a display name only. The dialog chooses the directory,
// and the extension always comes from a supported local attachment.
fn suggested_name(name: &str, extension: &str) -> String {
    let stem: String = Path::new(name)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .chars()
        .filter(|c| c.is_alphanumeric() || " _-()".contains(*c))
        .take(100)
        .collect();
    let stem = stem.trim();
    let stem = if stem.is_empty() || is_reserved_name(stem) {
        "Lineup"
    } else {
        stem
    };
    format!("{stem}.{extension}")
}

fn is_reserved_name(stem: &str) -> bool {
    let s = stem.to_ascii_uppercase();
    matches!(s.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (s.len() == 4
            && (s.starts_with("COM") || s.starts_with("LPT"))
            && s.as_bytes()[3].is_ascii_digit())
}

fn copy_original(source: &Path, destination: &Path) -> Result<()> {
    let ext = source
        .extension()
        .and_then(|s| s.to_str())
        .context("image type")?;
    ensure!(
        destination
            .extension()
            .and_then(|s| s.to_str())
            .is_some_and(|s| s.eq_ignore_ascii_case(ext))
    );
    let mut file = std::fs::File::open(source)?;
    let mut temp = tempfile::NamedTempFile::new_in(destination.parent().context("folder")?)?;
    std::io::copy(&mut file, &mut temp)?;
    super::mark_downloaded_file(temp.path());
    temp.persist(destination)?;
    Ok(())
}

pub(super) fn save(view: &WebView, dir: &Path, file: &str, name: &str) -> Result<bool> {
    ensure!(super::safe_attachment_filename(file) && content_type(file).is_some());
    let source = dir.join(file);
    ensure!(source.is_file());
    let ext = source
        .extension()
        .and_then(|s| s.to_str())
        .context("image type")?;
    let mut owner = HWND::default();
    let filter = HSTRING::from(format!("*.{ext}"));
    let label = HSTRING::from(ext.to_ascii_uppercase());
    // WebView2's UI thread owns both the parent HWND and the COM dialog.
    let destination = unsafe {
        view.controller().ParentWindow(&mut owner)?;
        let dialog: IFileSaveDialog =
            CoCreateInstance(&FileSaveDialog, None, CLSCTX_INPROC_SERVER)?;
        dialog.SetOptions(
            dialog.GetOptions()?
                | FOS_FORCEFILESYSTEM
                | FOS_PATHMUSTEXIST
                | FOS_NODEREFERENCELINKS
                | FOS_OVERWRITEPROMPT
                | FOS_STRICTFILETYPES,
        )?;
        dialog.SetFileTypes(&[COMDLG_FILTERSPEC {
            pszName: PCWSTR(label.as_ptr()),
            pszSpec: PCWSTR(filter.as_ptr()),
        }])?;
        dialog.SetDefaultExtension(&HSTRING::from(ext))?;
        dialog.SetFileName(&HSTRING::from(suggested_name(name, ext)))?;
        if let Err(e) = dialog.Show(Some(owner)) {
            if e.code() == HRESULT::from_win32(ERROR_CANCELLED.0) {
                return Ok(false);
            }
            return Err(e.into());
        }
        let path = dialog.GetResult()?.GetDisplayName(SIGDN_FILESYSPATH)?;
        let owned = path.to_hstring();
        CoTaskMemFree(Some(path.0.cast()));
        std::path::PathBuf::from(owned.to_os_string())
    };
    copy_original(&source, &destination)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn original_bytes_reach_the_viewer_and_save_dialog_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let data = include_bytes!("../../docs/preview.png");
        let source = dir.path().join("photo.png");
        let save = dir.path().join("Мой скриншот.png");
        std::fs::write(&source, data).unwrap();
        let response = super::super::asset(
            "/att/photo.png",
            dir.path(),
            dir.path(),
            &Default::default(),
        );
        assert_eq!(response.headers()["Content-Type"], "image/png");
        assert_eq!(response.body().as_ref(), data);
        copy_original(&source, &save).unwrap();
        assert_eq!(std::fs::read(save).unwrap(), data);
        assert!(copy_original(&source, &dir.path().join("photo.exe")).is_err());
    }

    #[test]
    fn names_stay_inside_the_dialog_and_keep_the_original_type() {
        assert_eq!(suggested_name("../Фотка 1.jpg", "jpg"), "Фотка 1.jpg");
        assert_eq!(suggested_name("NUL.png", "png"), "Lineup.png");
        assert_eq!(content_type("TEST.JPEG"), Some("image/jpeg"));
        assert_eq!(content_type("image.png.lnk"), None);
    }
}
