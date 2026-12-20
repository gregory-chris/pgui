use crate::sql::completion::{Catalog, complete};
use gpui::{App, AppContext as _, Task, Window};
use gpui_component::input::{CompletionProvider, Rope, RopeExt};
use lsp_types::{
    CompletionContext, CompletionItem, CompletionResponse, CompletionTextEdit, Range, TextEdit,
};
use std::{cell::RefCell, rc::Rc, sync::Arc};

#[derive(Default)]
struct Inputs {
    standard_strings: bool,
    catalog: Arc<Catalog>,
    generation: u64,
}

#[derive(Clone, Default)]
pub(super) struct Provider(Rc<RefCell<Inputs>>);

impl Provider {
    pub fn set(&self, standard_strings: bool, catalog: Arc<Catalog>) {
        let mut inputs = self.0.borrow_mut();
        inputs.standard_strings = standard_strings;
        inputs.catalog = catalog;
        inputs.generation = inputs.generation.wrapping_add(1);
    }

    pub fn invalidate(&self) {
        let mut inputs = self.0.borrow_mut();
        inputs.generation = inputs.generation.wrapping_add(1);
    }
}

impl CompletionProvider for Provider {
    fn completions(
        &self,
        text: &Rope,
        offset: usize,
        _: CompletionContext,
        _: &mut Window,
        cx: &mut App,
    ) -> Task<anyhow::Result<CompletionResponse>> {
        let inputs = self.0.borrow();
        let generation = inputs.generation;
        let settings = inputs.standard_strings;
        let catalog = inputs.catalog.clone();
        let text = text.clone();
        let current = self.0.clone();
        let work = cx.background_spawn(async move {
            complete(&text.to_string(), offset, settings, &catalog)
                .into_iter()
                .take(100)
                .map(|suggestion| CompletionItem {
                    label: suggestion.label,
                    text_edit: Some(CompletionTextEdit::Edit(TextEdit {
                        range: Range::new(
                            text.offset_to_position(suggestion.range.start),
                            text.offset_to_position(suggestion.range.end),
                        ),
                        new_text: suggestion.replacement,
                    })),
                    ..Default::default()
                })
                .collect::<Vec<_>>()
        });
        cx.spawn(async move |_| {
            let items = work.await;
            Ok(CompletionResponse::Array(
                if current.borrow().generation == generation {
                    items
                } else {
                    Vec::new()
                },
            ))
        })
    }

    fn is_completion_trigger(&self, _: usize, new_text: &str, _: &mut App) -> bool {
        new_text
            .chars()
            .last()
            .is_some_and(|ch| ch.is_alphanumeric() || matches!(ch, '_' | '$' | '.' | '"'))
    }
}
