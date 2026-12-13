//! The short messages at the bottom of the window.

/// Shows `message` as it is: a toast reads its title as markup, where the `&` of a file name hides
/// the full text.
pub(crate) fn show(message: &str, toasts: &adw::ToastOverlay) {
    let toast = adw::Toast::builder()
        .title(message)
        .use_markup(false)
        .build();
    toasts.add_toast(toast);
}
