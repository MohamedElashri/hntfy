use adw::prelude::*;

pub fn column(spacing: i32) -> gtk::Box {
    gtk::Box::new(gtk::Orientation::Vertical, spacing)
}
pub fn row(spacing: i32) -> gtk::Box {
    gtk::Box::new(gtk::Orientation::Horizontal, spacing)
}

pub fn label(text: &str, classes: &[&str]) -> gtk::Label {
    gtk::Label::builder()
        .label(text)
        .xalign(0.0)
        .css_classes(classes)
        .build()
}

pub fn compact_label(text: &str, classes: &[&str]) -> gtk::Label {
    let label = label(text, classes);
    label.set_ellipsize(gtk::pango::EllipsizeMode::End);
    label.set_max_width_chars(55);
    label
}

pub fn wrap(label: &gtk::Label) {
    label.set_wrap(true);
    label.set_wrap_mode(gtk::pango::WrapMode::WordChar);
}

pub fn image(icon: &str, size: i32) -> gtk::Image {
    let image = gtk::Image::from_icon_name(icon);
    image.set_pixel_size(size);
    image
}

pub fn icon_button(icon: &str, title: &str, action: Option<&str>) -> gtk::Button {
    let button = gtk::Button::builder()
        .icon_name(icon)
        .tooltip_text(title)
        .css_classes(["flat"])
        .build();
    button.update_property(&[gtk::accessible::Property::Label(title)]);
    button.set_action_name(action);
    button
}

pub fn text_button(icon: &str, title: &str, action: Option<&str>) -> gtk::Button {
    let content = adw::ButtonContent::builder()
        .icon_name(icon)
        .label(title)
        .build();
    let button = gtk::Button::builder().child(&content).build();
    button.set_action_name(action);
    button
}

pub fn combo(title: &str, choices: &[&str], selected: u32) -> adw::ComboRow {
    adw::ComboRow::builder()
        .title(title)
        .model(&gtk::StringList::new(choices))
        .selected(selected)
        .build()
}

pub fn group(parent: &gtk::Box, title: &str, rows: &[&gtk::Widget]) {
    let group = adw::PreferencesGroup::builder().title(title).build();
    for child in rows {
        group.add(*child);
    }
    parent.append(&group);
}
