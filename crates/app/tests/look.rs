//! Renders the desktop app's look to PNG files, to judge a style change by eye:
//! `CLEANROOM_LOOK_DIR=/tmp/look cargo test -p cleanroom --test look -- --ignored`.
//! Ignored by default: it needs a GPU (wgpu), which test machines may not have.

use cleanroom::ui::common::{self, Config, Shared};
use cleanroom::ui::pages::{Page, StoragePage, ToolsPage};
use egui_kittest::Harness;

const PAGES: [&str; 7] = ["🖼  Gallery", "➕  Import", "🗐  Deduplicate", "💾  Storage", "⚙  Tools", "🌐  Servers", "☁  Remote"];

fn save(harness: &mut Harness<'_, impl Sized>, name: &str) {
    let Some(dir) = std::env::var_os("CLEANROOM_LOOK_DIR") else { return };
    std::fs::create_dir_all(&dir).unwrap();
    let image = harness.render().expect("a GPU to render with");
    image.save(std::path::Path::new(&dir).join(format!("{name}.png"))).unwrap();
}

fn frame(ui: &mut eframe::egui::Ui, selected: usize, page: &mut dyn Page, shared: &mut Shared) {
    common::apply_style(ui.ctx());
    let t = common::theme();
    eframe::egui::SidePanel::left("navigation")
        .exact_width(210.0)
        .resizable(false)
        .show_separator_line(false)
        .frame(eframe::egui::Frame::new().fill(t.panel).inner_margin(eframe::egui::Margin::symmetric(14, 22)))
        .show_inside(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 0.0;
                ui.label(eframe::egui::RichText::new("clean").strong().size(25.0));
                ui.label(eframe::egui::RichText::new("room").strong().size(25.0).color(t.accent));
            });
            ui.add_space(18.0);
            for (index, label) in PAGES.iter().enumerate() {
                common::nav_pill(ui, label, index == selected);
            }
        });
    eframe::egui::CentralPanel::default()
        .frame(eframe::egui::Frame::new().fill(t.bg).inner_margin(eframe::egui::Margin::symmetric(26, 18)))
        .show_inside(ui, |ui| page.show(ui, shared));
}

#[test]
#[ignore = "needs a GPU; run by hand to look at the style"]
fn render_the_main_pages() {
    let home = tempfile::tempdir().unwrap();
    std::env::set_var("HOME", home.path());
    for (name, selected, page) in [("tools", 4usize, Box::new(ToolsPage::new()) as Box<dyn Page>),
                                   ("storage", 3, Box::new(StoragePage::new()))] {
        let mut harness = Harness::builder().with_size([1280.0, 820.0]).build_ui_state(
            move |ui, (page, shared): &mut (Box<dyn Page>, Shared)| frame(ui, selected, page.as_mut(), shared),
            (page, Shared::new(Config::load())),
        );
        for _ in 0..4 {
            harness.step();
        }
        save(&mut harness, name);
    }
}
