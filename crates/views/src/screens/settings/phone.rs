use gpui::prelude::*;
use gpui::{AnyElement, ClipboardItem, Context, SharedString, div};
use i18n::t;
use state::phone;
use ui::{ActiveTheme as _, Button, Label};

use super::Row;
use super::{Group, SettingsView, Slot};

impl SettingsView {
    /// The phone group: the code and address the Sonora phone app is paired with. The address
    /// row stands only once a code has been made, since no phone is answered before that.
    pub(super) fn phone_groups(&self) -> Vec<Group> {
        let mut slots = vec![Slot::PhoneCode];
        if phone::paired() {
            slots.push(Slot::PhoneAddress);
            slots.push(Slot::PhoneConnected);
        }
        vec![Group::new("settings-group-phone").rows(slots)]
    }

    /// The pairing code with a button that copies it, for as long as this run of Sonora is the
    /// one that made it; after that, as the code is not kept, that there is one and a button
    /// that makes another; or the button that makes the first.
    pub(super) fn phone_code_row(&self, cx: &mut Context<Self>) -> AnyElement {
        let muted = cx.theme().muted_foreground;
        let control = match phone::code() {
            None if phone::paired() => div()
                .flex()
                .items_center()
                .gap_3()
                .child(
                    Label::new(t!("settings-phone-code-kept"))
                        .spoken("phone-code-kept")
                        .text_color(muted),
                )
                .child(
                    Button::new("phone-code-renew")
                        .label(t!("settings-phone-renew"))
                        .small()
                        .outline()
                        .on_click(cx.listener(|_, _, _, cx| {
                            phone::renew();
                            cx.notify();
                        })),
                ),
            Some(code) => div()
                .flex()
                .items_center()
                .gap_3()
                .child(Label::new(SharedString::from(code.clone())).spoken("phone-code"))
                .child(
                    Button::new("phone-code-copy")
                        .label(t!("common-copy"))
                        .small()
                        .outline()
                        .on_click(cx.listener(move |_, _, _, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(code.clone()));
                        })),
                ),
            None => div().child(
                Button::new("phone-code-make")
                    .label(t!("settings-phone-pair"))
                    .small()
                    .outline()
                    .on_click(cx.listener(|_, _, _, cx| {
                        phone::code_or_new();
                        cx.notify();
                    })),
            ),
        };
        Row::new(t!("settings-phone-code"), control)
            .detail(t!("settings-phone-code-detail"))
            .into_any_element()
    }

    /// The phones that have the app open and are connected right now, by the names they gave,
    /// as they stood when the settings were drawn.
    pub(super) fn phone_connected_row(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let mut names: Vec<String> = phone::named().into_iter().map(|phone| phone.name).collect();
        if phone::unnamed() {
            names.push(t!("settings-phone-connected-unnamed").to_string());
        }
        let connected = match names.is_empty() {
            true => t!("settings-phone-connected-none"),
            false => SharedString::from(names.join(", ")),
        };
        Row::new(
            t!("settings-phone-connected"),
            Label::new(connected)
                .spoken("phone-connected")
                .text_color(theme.muted_foreground),
        )
        .detail(t!("settings-phone-connected-detail"))
        .into_any_element()
    }

    /// Where the phone finds this computer: its address on the local network and the port.
    pub(super) fn phone_address_row(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let address = phone::address().map_or_else(
            || t!("settings-phone-no-network"),
            |address| SharedString::from(format!("{address}:{}", phone::PORT)),
        );
        Row::new(
            t!("settings-phone-address"),
            Label::new(address)
                .spoken("phone-address")
                .text_color(theme.muted_foreground),
        )
        .detail(t!("settings-phone-address-detail"))
        .into_any_element()
    }
}
