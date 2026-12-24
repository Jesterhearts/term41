use std::path::Path;

use percent_encoding::NON_ALPHANUMERIC;
use percent_encoding::utf8_percent_encode;
use windows::Data::Xml::Dom::XmlDocument;
use windows::UI::Notifications::ToastNotification;
use windows::UI::Notifications::ToastNotificationManager;
use windows::UI::Notifications::ToastNotificationPriority;
use windows::core::HSTRING;

use super::Banner;
use super::Result;

// Use the same unpackaged application identity as notify-rust.
const APP: &str = r"{1AC14E77-02E7-4E5D-B744-2EB1AE5198B7}\WindowsPowerShell\v1.0\powershell.exe";
const GROUP: &str = "term41";

pub(super) fn close(id: &str) -> Result<()> {
    ToastNotificationManager::History()?.RemoveGroupedTagWithId(
        &id.into(),
        &GROUP.into(),
        &APP.into(),
    )?;
    Ok(())
}

pub(super) fn show(
    id: &str,
    banner: &Banner,
    icon: Option<&Path>,
) -> Result<()> {
    let document = XmlDocument::new()?;
    document.LoadXml(&HSTRING::from(
        "<toast><visual><binding template=\"ToastGeneric\"/></visual></toast>",
    ))?;
    let binding = document.GetElementsByTagName(&"binding".into())?.Item(0)?;
    for text in [&banner.title, &banner.body] {
        let node = document.CreateElement(&"text".into())?;
        node.AppendChild(&document.CreateTextNode(&text.as_str().into())?)?;
        binding.AppendChild(&node)?;
    }
    if let Some(path) = icon.and_then(Path::to_str) {
        let path = path
            .strip_prefix(r"\\?\")
            .unwrap_or(path)
            .replace('\\', "/");
        const ESCAPE: &percent_encoding::AsciiSet = &NON_ALPHANUMERIC
            .remove(b'/')
            .remove(b':')
            .remove(b'.')
            .remove(b'-')
            .remove(b'_');
        let uri = format!("file:///{}", utf8_percent_encode(&path, ESCAPE));
        let node = document.CreateElement(&"image".into())?;
        node.SetAttribute(&"placement".into(), &"appLogoOverride".into())?;
        node.SetAttribute(&"src".into(), &HSTRING::from(uri))?;
        binding.AppendChild(&node)?;
    }
    let toast = ToastNotification::CreateToastNotification(&document)?;
    toast.SetTag(&id.into())?;
    toast.SetGroup(&GROUP.into())?;
    match banner.urgency {
        crate::Urgency::Low => toast.SetSuppressPopup(true)?,
        crate::Urgency::Critical => toast.SetPriority(ToastNotificationPriority::High)?,
        crate::Urgency::Normal => {}
    }
    ToastNotificationManager::CreateToastNotifierWithId(&APP.into())?.Show(&toast)?;
    Ok(())
}
