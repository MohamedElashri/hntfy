use crate::model::APP_ID;
use glib::{
    Variant,
    variant::{ObjectPath, ToVariant},
};
use std::{cell::RefCell, collections::HashMap, rc::Rc};

const WATCHER: &str = "org.kde.StatusNotifierWatcher";
const ITEM_PATH: &str = "/StatusNotifierItem";
const MENU_PATH: &str = "/MenuBar";
const ROOT: i32 = 0;
const OPEN: i32 = 1;
const QUIT: i32 = 2;
const MENU_IDS: [i32; 3] = [ROOT, OPEN, QUIT];

type Pixmaps = Vec<(i32, i32, Vec<u8>)>;
type Properties = HashMap<&'static str, Variant>;
type MenuEvent = (i32, String, Variant, u32);

pub enum Action {
    Open(Option<String>),
    Quit,
}

pub struct Tray {
    connection: gio::DBusConnection,
    objects: Vec<gio::RegistrationId>,
    unwatch: Option<Box<dyn FnOnce()>>,
}

impl Tray {
    pub fn new(
        connection: gio::DBusConnection,
        run: impl Fn(Action) + 'static,
    ) -> Result<Self, glib::Error> {
        let interfaces = gio::DBusNodeInfo::for_xml(include_str!("tray.xml"))?;
        let item = interfaces
            .lookup_interface("org.kde.StatusNotifierItem")
            .unwrap();
        let menu = interfaces
            .lookup_interface("com.canonical.dbusmenu")
            .unwrap();
        let mut tray = Self {
            connection,
            objects: Vec::new(),
            unwatch: None,
        };
        let run = Rc::new(run);
        let token = Rc::new(RefCell::new(None::<(String, String)>));
        let item_run = run.clone();
        let item_token = token.clone();
        let pixmaps = icon_pixmaps();
        let menu_path = ObjectPath::try_from(MENU_PATH).unwrap();
        tray.objects.push(
            tray.connection
                .register_object(ITEM_PATH, &item)
                .property(move |_, _, _, _, property| match property {
                    "Category" => "Communications".to_variant(),
                    "Id" | "IconName" => APP_ID.to_variant(),
                    "Title" => "Hntfy".to_variant(),
                    "Status" => "Active".to_variant(),
                    "WindowId" => 0i32.to_variant(),
                    "IconPixmap" => pixmaps.to_variant(),
                    "OverlayIconPixmap" | "AttentionIconPixmap" => Pixmaps::new().to_variant(),
                    "ToolTip" => (APP_ID, &pixmaps, "Hntfy", "ntfy notifications").to_variant(),
                    "ItemIsMenu" => false.to_variant(),
                    "Menu" => menu_path.to_variant(),
                    "IconThemePath" | "AttentionIconName" | "OverlayIconName" => "".to_variant(),
                    _ => unreachable!(),
                })
                .method_call(move |_, sender, _, _, method, parameters, reply| {
                    match method {
                        "Activate" | "SecondaryActivate" => {
                            let token = take_token(&item_token, sender);
                            item_run(Action::Open(token));
                        }
                        "ProvideXdgActivationToken" => {
                            let (value,) = parameters.get::<(String,)>().unwrap();
                            item_token.replace(sender.map(|sender| (sender.to_owned(), value)));
                        }
                        "ContextMenu" | "Scroll" => {}
                        _ => unreachable!(),
                    }
                    reply.return_value(None);
                })
                .build()?,
        );
        tray.objects.push(
            tray.connection
                .register_object(MENU_PATH, &menu)
                .property(|_, _, _, _, property| match property {
                    "Version" => 4u32.to_variant(),
                    "TextDirection" => "ltr".to_variant(),
                    "Status" => "normal".to_variant(),
                    "IconThemePath" => Vec::<String>::new().to_variant(),
                    _ => unreachable!(),
                })
                .method_call(move |_, sender, _, _, method, parameters, reply| {
                    let result = menu_call(method, parameters, |id, event| {
                        if event == "clicked" {
                            match id {
                                OPEN => run(Action::Open(take_token(&token, sender))),
                                QUIT => {
                                    take_token(&token, sender);
                                    run(Action::Quit);
                                }
                                _ => {}
                            }
                        }
                    });
                    reply.return_result(result);
                })
                .build()?,
        );

        // Panels and extensions can start or restart while Hntfy is running.
        let watcher = gio::bus_watch_name_on_connection(
            &tray.connection,
            WATCHER,
            gio::BusNameWatcherFlags::NONE,
            |connection, _, owner| {
                // Use the connection name so a relaunch gets a fresh registration.
                let Some(service) = connection.unique_name() else {
                    return;
                };
                connection.call(
                    Some(owner),
                    "/StatusNotifierWatcher",
                    WATCHER,
                    "RegisterStatusNotifierItem",
                    Some(&(service.as_str(),).to_variant()),
                    None,
                    gio::DBusCallFlags::NONE,
                    5_000,
                    gio::Cancellable::NONE,
                    |result| {
                        if let Err(error) = result {
                            eprintln!("The tray watcher reported an error while registering Hntfy: {error}");
                        }
                    },
                );
            },
            |_, _| {},
        );
        tray.unwatch = Some(Box::new(move || gio::bus_unwatch_name(watcher)));
        Ok(tray)
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        if let Some(unwatch) = self.unwatch.take() {
            unwatch();
        }
        for object in self.objects.drain(..) {
            let _ = self.connection.unregister_object(object);
        }
    }
}

fn take_token(token: &RefCell<Option<(String, String)>>, sender: Option<&str>) -> Option<String> {
    let (owner, value) = token.take()?;
    (Some(owner.as_str()) == sender && !value.is_empty()).then_some(value)
}

fn icon_pixmaps() -> Pixmaps {
    let bytes = glib::Bytes::from_static(include_bytes!("../data/io.github.melashri.Hntfy.png"));
    let stream = gio::MemoryInputStream::from_bytes(&bytes);
    let Ok(icon) = gtk::gdk_pixbuf::Pixbuf::from_stream_at_scale(
        &stream,
        48,
        48,
        true,
        gio::Cancellable::NONE,
    ) else {
        return Vec::new();
    };
    let width = icon.width() as usize;
    let height = icon.height() as usize;
    let stride = icon.rowstride() as usize;
    let channels = icon.n_channels() as usize;
    let pixels = icon.read_pixel_bytes();
    let mut argb = Vec::with_capacity(width * height * 4);
    // StatusNotifierItem pixmaps use ARGB32 in network byte order.
    for row in 0..height {
        let start = row * stride;
        for pixel in pixels[start..start + width * channels].chunks_exact(channels) {
            argb.push(pixel.get(3).copied().unwrap_or(255));
            argb.extend_from_slice(&pixel[..3]);
        }
    }
    vec![(icon.width(), icon.height(), argb)]
}

fn menu_properties(id: i32, names: &[String]) -> Option<Properties> {
    let (name, value) = match id {
        ROOT => ("children-display", "submenu"),
        OPEN => ("label", "Open Hntfy"),
        QUIT => ("label", "Quit"),
        _ => return None,
    };
    let mut properties = HashMap::new();
    if names.is_empty() || names.iter().any(|requested| requested == name) {
        properties.insert(name, value.to_variant());
    }
    Some(properties)
}

fn menu_call(
    method: &str,
    parameters: Variant,
    dispatch: impl Fn(i32, &str),
) -> Result<Option<Variant>, glib::Error> {
    let invalid_item = || glib::Error::new(gio::DBusError::InvalidArgs, "Unknown menu item");
    let response = match method {
        "GetLayout" => {
            let (id, depth, names) = parameters.get::<(i32, i32, Vec<String>)>().unwrap();
            let properties = menu_properties(id, &names).ok_or_else(invalid_item)?;
            let mut children = Vec::new();
            if id == ROOT && depth != 0 {
                for id in [OPEN, QUIT] {
                    let properties = menu_properties(id, &names).unwrap();
                    children.push((id, properties, Vec::<Variant>::new()).to_variant());
                }
            }
            (1u32, (id, properties, children)).to_variant()
        }
        "GetGroupProperties" => {
            let (ids, names) = parameters.get::<(Vec<i32>, Vec<String>)>().unwrap();
            let ids = if ids.is_empty() { &MENU_IDS[..] } else { &ids };
            let items: Vec<_> = ids
                .iter()
                .filter_map(|&id| menu_properties(id, &names).map(|properties| (id, properties)))
                .collect();
            (items,).to_variant()
        }
        "GetProperty" => {
            let (id, name) = parameters.get::<(i32, String)>().unwrap();
            let mut properties = menu_properties(id, &[]).ok_or_else(invalid_item)?;
            let value = match properties.remove(name.as_str()) {
                Some(value) => value,
                None => match name.as_str() {
                    "enabled" | "visible" => true.to_variant(),
                    "type" => "standard".to_variant(),
                    "label" | "children-display" | "icon-name" | "toggle-type" => "".to_variant(),
                    "icon-data" => Vec::<u8>::new().to_variant(),
                    "shortcut" => Vec::<Vec<String>>::new().to_variant(),
                    "toggle-state" => (-1i32).to_variant(),
                    _ => {
                        return Err(glib::Error::new(
                            gio::DBusError::InvalidArgs,
                            "Unknown menu property",
                        ));
                    }
                },
            };
            (value,).to_variant()
        }
        "Event" => {
            let (id, event, _, _) = parameters.get::<MenuEvent>().unwrap();
            if !MENU_IDS.contains(&id) {
                return Err(invalid_item());
            }
            dispatch(id, &event);
            return Ok(None);
        }
        "EventGroup" => {
            let (events,) = parameters.get::<(Vec<MenuEvent>,)>().unwrap();
            let mut errors = Vec::new();
            for (id, event, _, _) in events {
                if MENU_IDS.contains(&id) {
                    dispatch(id, &event);
                } else {
                    errors.push(id);
                }
            }
            (errors,).to_variant()
        }
        "AboutToShow" => {
            let (id,) = parameters.get::<(i32,)>().unwrap();
            if !MENU_IDS.contains(&id) {
                return Err(invalid_item());
            }
            (false,).to_variant()
        }
        "AboutToShowGroup" => {
            let (ids,) = parameters.get::<(Vec<i32>,)>().unwrap();
            let errors: Vec<_> = ids
                .into_iter()
                .filter(|id| !MENU_IDS.contains(id))
                .collect();
            (Vec::<i32>::new(), errors).to_variant()
        }
        _ => unreachable!(),
    };
    Ok(Some(response))
}
