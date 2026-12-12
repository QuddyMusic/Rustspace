//! Настройки → «Медиа»: локальный дисковый кэш медиа на этом устройстве
//! ([`crate::media_cache`]).

use super::dialogs::{card, page_title};
use crate::i18n::tr;
use crate::theme;
use crate::widgets;

/// Максимальный размер кэша в мегабайтах.
const MAX_CACHE_MB: u32 = 65_536;

/// Рисует страницу.
pub(crate) fn page(ui: &mut egui::Ui) {
    page_title(ui, tr("Медиа"));
    media_cache_card(ui);
}

fn media_cache_card(ui: &mut egui::Ui) {
    card(ui, |ui| {
        widgets::section_label(ui, tr("Кэш медиа на этом устройстве"));
        ui.add_space(6.0);
        let mut mb = crate::prefs::get().media_cache_mb;
        let before = mb;
        ui.add(
            egui::DragValue::new(&mut mb)
                .range(0..=MAX_CACHE_MB)
                .speed(8.0)
                .suffix(" МБ"),
        );
        if mb != before {
            crate::prefs::update(|p| p.media_cache_mb = mb);
            crate::media_cache::apply(u64::from(mb) * 1024 * 1024);
        }
        ui.add_space(6.0);
        ui.label(
            theme::muted(tr(
                "Просмотренные картинки, аудио и видео сохраняются на диске, \
                 чтобы повторный показ не дёргал сеть. Ноль — выключено.",
            ))
            .size(12.5),
        );
    });
}
