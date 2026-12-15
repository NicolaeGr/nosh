//! The `menus` builtin. It lists every menu that is not hidden.

use std::sync::Arc;

use async_trait::async_trait;

use super::{menu_entry_item, MenuSource, SourceEnv, SourceError};
use crate::menu::model::{MenuDef, MenuItem};
use crate::menu::query::SearchIndex;

pub struct MenusSource {
    index: SearchIndex,
}

impl MenusSource {
    pub fn new(env: Arc<SourceEnv>) -> Self {
        let mut entries: Vec<(&String, &MenuDef)> =
            env.menus.iter().filter(|(_, def)| !def.hidden).collect();
        // The map is in id order, which settles equal titles.
        entries.sort_by_cached_key(|(_, def)| def.title.to_lowercase());

        let items = entries
            .into_iter()
            .map(|(id, def)| menu_entry_item(id, def))
            .collect();
        Self {
            index: SearchIndex::new(items),
        }
    }
}

#[async_trait]
impl MenuSource for MenusSource {
    async fn query(&self, query: &str) -> Result<Vec<MenuItem>, SourceError> {
        Ok(self.index.search(query, usize::MAX))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::menu::model::MenuIcon;
    use crate::menu::source::MENU_ICON;
    use crate::menu::usage::Usage;

    fn source() -> MenusSource {
        let config = crate::menu::config::parse_menus(
            r#"
            schema = 1

            [menu.alpha]
            title = "Alpha"
            hidden = true

            [menu.alpha.source]
            type = "builtin"
            name = "static"

            [menu.beta]
            title = "Beta"

            [menu.beta.source]
            type = "builtin"
            name = "static"

            [menu.zeta]
            title = "Zeta"
            icon = "preferences-desktop-theme-symbolic"

            [menu.zeta.source]
            type = "builtin"
            name = "static"
            "#,
        )
        .unwrap();

        let env = SourceEnv {
            home: std::path::PathBuf::new(),
            config_dir: std::path::PathBuf::new(),
            data_dirs: Vec::new(),
            menus: Arc::new(config.menus),
            usage: Arc::new(Usage::empty()),
        };
        MenusSource::new(Arc::new(env))
    }

    #[tokio::test]
    async fn lists_visible_menus_in_title_order() {
        let items = source().query("").await.unwrap();

        assert_eq!(items.len(), 2);
        assert_eq!(items[0].id, "menu-beta");
        assert_eq!(items[0].name, "Beta");
        assert_eq!(items[0].icon, Some(MenuIcon::Named(MENU_ICON.to_string())));
        assert_eq!(items[1].id, "menu-zeta");
        assert_eq!(
            items[1].icon,
            Some(MenuIcon::Named(
                "preferences-desktop-theme-symbolic".to_string()
            ))
        );

        let action = items[1].action.as_ref().unwrap();
        assert_eq!(
            &action.command[1..],
            &["menu".to_string(), "zeta".to_string()]
        );
    }
}
