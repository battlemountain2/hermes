use super::*;
use gtk::glib::translate::IntoGlib;

fn pump() {
    let until = Instant::now() + Duration::from_millis(400);
    while Instant::now() < until {
        while glib::MainContext::default().iteration(false) {}
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn descendants(root: &gtk::Widget) -> Vec<gtk::Widget> {
    let mut found = vec![root.clone()];
    let mut index = 0;
    while index < found.len() {
        let children = std::iter::successors(found[index].first_child(), |c| c.next_sibling());
        found.extend(children.collect::<Vec<_>>());
        index += 1;
    }
    found
}

/// Presses the right button on `target`, as every ancestor's gesture sees it.
fn right_click(target: &gtk::Widget) {
    for ancestor in std::iter::successors(Some(target.clone()), |widget| widget.parent()) {
        let Some(point) = target.compute_point(&ancestor, &gtk::graphene::Point::new(20.0, 20.0))
        else {
            continue;
        };
        let controllers = ancestor.observe_controllers();
        for index in 0..controllers.n_items() {
            if let Some(click) = controllers.item(index).and_downcast::<gtk::GestureClick>()
                && click.button() == 3
            {
                let (x, y) = (f64::from(point.x()), f64::from(point.y()));
                click.emit_by_name::<()>("pressed", &[&1i32, &x, &y]);
            }
        }
    }
}

/// Presses `key` as the focused widget and each of its ancestors see it.
fn press(window: &gtk::Window, key: gtk::gdk::Key) {
    let focused = gtk::prelude::GtkWindowExt::focus(window).expect("something has the keyboard");
    for widget in std::iter::successors(Some(focused), |widget| widget.parent()) {
        let controllers = widget.observe_controllers();
        for index in 0..controllers.n_items() {
            if let Some(keys) = controllers
                .item(index)
                .and_downcast::<gtk::EventControllerKey>()
                && keys.emit_by_name::<bool>(
                    "key-pressed",
                    &[&key.into_glib(), &0u32, &gtk::gdk::ModifierType::empty()],
                )
            {
                return pump();
            }
        }
    }
}

#[test]
#[ignore = "Requires isolated GTK display; generated grouped Grid tiles"]
fn grouped_grid_tiles_open_the_file_menu_and_request_a_preview() {
    gtk::init().expect("initialize the isolated GTK display");
    crate::assets::prepare().expect("register embedded test assets");
    let _theme = crate::ui::theme::ThemeManager::shared();
    let root = std::env::temp_dir().join(format!("hermes-grid-tiles-{}", std::process::id()));
    std::fs::create_dir_all(root.join("Folder")).expect("create generated fixture directory");
    std::fs::write(root.join("notes.txt"), "generated").expect("write generated fixture");

    let view = BrowserView::new(
        Rc::new(crate::adapters::LocalFileSource),
        PeekBehavior::default(),
    );
    view.set_view_mode(BrowserMode::Grid);
    let window = gtk::Window::builder()
        .default_width(900)
        .default_height(600)
        .child(&view.widget())
        .build();
    window.present();
    view.browser().navigate(Location::local(&root));
    pump();

    let tile = descendants(&view.widget())
        .into_iter()
        .filter(|widget| widget.has_css_class("grid-section-tile") && widget.is_mapped())
        .find(|widget| widget.tooltip_text().as_deref() == Some("notes.txt"))
        .and_downcast::<gtk::ToggleButton>()
        .expect("the overview shows the file as a tile");

    let deadline = Instant::now() + Duration::from_secs(10);
    while tile.width() == 0 && Instant::now() < deadline {
        pump();
    }
    assert!(tile.width() > 0, "the overview is laid out");

    let focused =
        gtk::prelude::GtkWindowExt::focus(&window).expect("the overview has the keyboard");
    assert!(
        focused.is_mapped(),
        "keys must not go to a hidden widget, got {}",
        focused.type_()
    );

    press(&window, gtk::gdk::Key::Right);
    let first = view.browser().selected_entries();
    assert_eq!(first.len(), 1, "the first arrow press selects");
    assert_eq!(first[0].display_name, "Folder");

    // Checked before the next frame: GTK 4.14 closes a menu that does not fit
    // the small test screen while laying it out.
    right_click(tile.upcast_ref());
    let open_menus: Vec<_> = descendants(&view.widget())
        .into_iter()
        .filter(|widget| widget.is::<gtk::Popover>() && widget.is_visible())
        .collect();
    assert_eq!(open_menus.len(), 1, "exactly one menu opens");
    let menu = descendants(&open_menus[0]);
    let title = menu
        .iter()
        .find(|widget| widget.has_css_class("item-context-title"))
        .and_then(|widget| widget.downcast_ref::<gtk::Label>())
        .expect("the menu belongs to a file, not the empty space");
    assert_eq!(title.text(), "notes.txt");
    let selected = view.browser().selected_entries();
    assert_eq!(selected.len(), 1);
    assert_eq!(selected[0].display_name, "notes.txt");
    let highlighted: Vec<_> = descendants(&view.widget())
        .into_iter()
        .filter(|widget| widget.has_css_class("grid-section-tile"))
        .filter(|widget| widget.state_flags().contains(gtk::StateFlags::CHECKED))
        .filter_map(|widget| widget.tooltip_text())
        .collect();
    assert_eq!(
        highlighted,
        ["notes.txt"],
        "only the menu's file is highlighted"
    );
    open_menus[0]
        .downcast_ref::<gtk::Popover>()
        .expect("an open menu")
        .popdown();
    pump();

    let previewed = Rc::new(RefCell::new(Vec::new()));
    let seen = previewed.clone();
    view.browser().observe(move |event| {
        if let BrowserEvent::PreviewRequested { entry } = event {
            seen.borrow_mut().push(entry.display_name.clone());
        }
    });
    tile.emit_clicked();
    pump();
    assert_eq!(*previewed.borrow(), ["notes.txt"]);
    view.set_single_click_previews(false);
    tile.emit_clicked();
    pump();
    assert_eq!(previewed.borrow().len(), 1, "the preference is respected");

    let selected = || -> Vec<_> {
        let entries = view.browser().selected_entries();
        entries
            .into_iter()
            .map(|entry| entry.display_name.clone())
            .collect()
    };
    view.browser().select(0, 0);
    pump();
    assert_eq!(selected(), ["Folder"]);
    press(&window, gtk::gdk::Key::Down);
    assert_eq!(selected(), ["notes.txt"], "Down moves to the next section");
    press(&window, gtk::gdk::Key::Left);
    assert_eq!(selected(), ["Folder"], "Left moves to the previous tile");

    window.close();
    std::fs::remove_dir_all(root).expect("remove generated fixture");
}
