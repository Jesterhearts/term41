use std::path::Path;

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
    if let Some(path) = icon {
        let node = document.CreateElement(&"image".into())?;
        node.SetAttribute(&"placement".into(), &"appLogoOverride".into())?;
        node.SetAttribute(&"src".into(), &HSTRING::from(path.as_os_str()))?;
        binding.AppendChild(&node)?;
    }
    let toast = ToastNotification::CreateToastNotification(&document)?;
    toast.SetTag(&id.into())?;
    toast.SetGroup(&GROUP.into())?;
    match banner.urgency {
        0 => toast.SetSuppressPopup(true)?,
        2 => toast.SetPriority(ToastNotificationPriority::High)?,
        _ => {}
    }
    ToastNotificationManager::CreateToastNotifierWithId(&APP.into())?.Show(&toast)?;
    Ok(())
}
