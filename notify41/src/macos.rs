use std::path::Path;
use std::sync::OnceLock;
use std::sync::mpsc;
use std::time::Duration;

use block2::RcBlock;
use objc2::rc::autoreleasepool;
use objc2::runtime::Bool;
use objc2_foundation::NSArray;
use objc2_foundation::NSBundle;
use objc2_foundation::NSError;
use objc2_foundation::NSString;
use objc2_foundation::NSURL;
use objc2_user_notifications::UNAuthorizationOptions;
use objc2_user_notifications::UNMutableNotificationContent;
use objc2_user_notifications::UNNotificationAttachment;
use objc2_user_notifications::UNNotificationInterruptionLevel;
use objc2_user_notifications::UNNotificationRequest;
use objc2_user_notifications::UNUserNotificationCenter;

use super::Banner;
use super::Result;

pub(crate) fn bundled() -> bool {
    static BUNDLED: OnceLock<bool> = OnceLock::new();
    *BUNDLED.get_or_init(|| {
        autoreleasepool(|_| {
            NSBundle::mainBundle()
                .bundleIdentifier()
                .is_some_and(|name| name.to_string() == "com.jesterhearts.term41")
        })
    })
}

pub(super) fn close(id: &str) -> Result<()> {
    autoreleasepool(|_| {
        if bundled() {
            let center = UNUserNotificationCenter::currentNotificationCenter();
            let ids = NSArray::from_retained_slice(&[NSString::from_str(id)]);
            center.removePendingNotificationRequestsWithIdentifiers(&ids);
            center.removeDeliveredNotificationsWithIdentifiers(&ids);
        }
        Ok(())
    })
}

fn request_permission(center: &UNUserNotificationCenter) -> Result<()> {
    use std::sync::atomic::AtomicBool;
    use std::sync::atomic::Ordering;

    // The OS still enforces changes in Settings on every delivery. Only
    // remember success so a later grant can recover from an earlier denial.
    static GRANTED: AtomicBool = AtomicBool::new(false);
    if GRANTED.load(Ordering::Relaxed) {
        return Ok(());
    }
    let (tx, rx) = mpsc::channel();
    let permission = RcBlock::new(move |granted: Bool, _: *mut NSError| {
        let _ = tx.send(granted.as_bool());
    });
    center.requestAuthorizationWithOptions_completionHandler(
        UNAuthorizationOptions::Alert,
        &permission,
    );
    if !rx.recv_timeout(Duration::from_secs(30))? {
        return Err("Notifications are disabled for term41".into());
    }
    GRANTED.store(true, Ordering::Relaxed);
    Ok(())
}

pub(super) fn show(
    id: &str,
    banner: &Banner,
    icon: Option<&Path>,
) -> Result<()> {
    autoreleasepool(|_| {
        // UserNotifications raises an exception for bare CLI executables.
        if !bundled() {
            notify_rust::Notification::new()
                .appname("term41")
                .summary(&banner.title)
                .body(&banner.body)
                .show()
                .map_err(|err| err.to_string())?;
            return Ok(());
        }
        let center = UNUserNotificationCenter::currentNotificationCenter();
        request_permission(&center)?;
        let content = UNMutableNotificationContent::new();
        content.setTitle(&NSString::from_str(&banner.title));
        content.setBody(&NSString::from_str(&banner.body));
        if objc2::available!(macos = 12.0) && banner.urgency == crate::Urgency::Low {
            content.setInterruptionLevel(UNNotificationInterruptionLevel::Passive);
        }
        if let Some(path) = icon.and_then(Path::to_str) {
            let url = NSURL::fileURLWithPath(&NSString::from_str(path));
            // SAFETY: No untyped options dictionary is supplied.
            let attachment = unsafe {
                UNNotificationAttachment::attachmentWithIdentifier_URL_options_error(
                    &NSString::from_str("icon"),
                    &url,
                    None,
                )
            };
            if let Ok(image) = attachment {
                content.setAttachments(&NSArray::from_retained_slice(&[image]));
            }
        }
        let request = UNNotificationRequest::requestWithIdentifier_content_trigger(
            &NSString::from_str(id),
            &content,
            None,
        );
        let (tx, rx) = mpsc::channel();
        let completion = RcBlock::new(move |error: *mut NSError| {
            let _ = tx.send(error.is_null());
        });
        center.addNotificationRequest_withCompletionHandler(&request, Some(&completion));
        if !rx.recv_timeout(Duration::from_secs(5))? {
            return Err("Notification delivery failed".into());
        }
        Ok(())
    })
}
