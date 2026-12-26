use std::collections::{BTreeMap, HashMap};
use std::io;
use std::sync::Arc;
use std::time::Duration;

use async_channel::{Receiver, Sender};
use tokio::task::JoinHandle;

use crate::event::Emitter;
use crate::menu::action::{expand_argv, spawn_action};
use crate::menu::config::{default_menus, load_menu_config};
use crate::menu::model::{dedupe_ids, After, ItemState, MenuDef, MenuItem, SearchMode};
use crate::menu::query::SearchIndex;
use crate::menu::source::{menu_source, MenuSource, SourceEnv, SourceError};
use crate::menu::MenuCommand;
use crate::paths::NoshPaths;

#[derive(Debug, Clone)]
pub enum MenuEvent {
    Opened {
        id: String,
        menu: Box<MenuDef>,
    },
    /// A new result set. `generation` increases for every request, so the UI
    /// can drop a late answer.
    Results {
        id: String,
        query: String,
        generation: u64,
        items: Vec<MenuItem>,
    },
    Failed {
        id: String,
        message: String,
    },
    Closed {
        id: String,
    },
    ActionFailed {
        id: String,
        message: String,
    },
    ActionDone {
        id: String,
        after: After,
    },
}

#[derive(Debug, Clone, Default)]
pub struct MenuServiceConfig {
    pub menus: Option<BTreeMap<String, MenuDef>>,
    pub paths: Option<NoshPaths>,
}

pub struct MenuService {
    menus: BTreeMap<String, MenuDef>,
    config_dir: Option<std::path::PathBuf>,
    env: Arc<SourceEnv>,
    sessions: HashMap<String, Session>,
}

struct Session {
    def: MenuDef,
    source: Arc<dyn MenuSource>,
    client_cache: Option<Arc<SearchIndex>>,
    loading: Option<u64>,
    last_results: Vec<MenuItem>,
    shown_generation: u64,
    query: String,
    generation: u64,
    settled_generation: u64,
    pending: Option<PendingActivation>,
    task: Option<JoinHandle<()>>,
}

impl Session {
    fn settled(&self) -> bool {
        self.settled_generation == self.generation
    }

    fn show(&mut self, id: String, items: Vec<MenuItem>, events: &Emitter<MenuEvent>) {
        self.last_results = items.clone();
        self.shown_generation = self.generation;
        self.settled_generation = self.generation;
        emit(
            events,
            MenuEvent::Results {
                id,
                query: self.query.clone(),
                generation: self.generation,
                items,
            },
        );
    }
}

struct PendingActivation {
    action: Option<String>,
}

struct Completion {
    id: String,
    generation: u64,
    result: Result<Loaded, SourceError>,
}

enum Loaded {
    Items(Vec<MenuItem>),
    Index(Arc<SearchIndex>),
}

enum QueryRequest {
    LoadAll,
    Query {
        query: String,
        limit: usize,
        debounce_ms: Option<u64>,
    },
}

struct Activation {
    id: String,
    after: After,
    item: MenuItem,
    source: Arc<dyn MenuSource>,
    result: io::Result<()>,
}

impl MenuService {
    pub fn new(config: MenuServiceConfig) -> Self {
        let config_dir = config.paths.as_ref().map(|paths| paths.config_dir.clone());

        let menus = config.menus.unwrap_or_else(|| default_menus().menus);

        let mut env = SourceEnv::from_env();
        if let Some(paths) = &config.paths {
            env = env.with_paths(paths);
        }
        env.menus = Arc::new(menus.clone());

        Self {
            menus,
            config_dir,
            env: Arc::new(env),
            sessions: HashMap::new(),
        }
    }

    /// Re-reads the menu files so a change reaches the next invocation. An open
    /// session keeps the definition it started with. The files are read on a
    /// blocking thread; commands wait so they keep their order.
    async fn refresh_menus(&mut self) {
        let Some(config_dir) = self.config_dir.clone() else {
            return;
        };

        let directory = config_dir.clone();
        let loaded = tokio::task::spawn_blocking(move || load_menu_config(&directory)).await;
        let Ok(loaded) = loaded else {
            tracing::warn!("the menu config reload was interrupted");
            return;
        };
        match loaded {
            Ok(config) => {
                if self.menus != config.menus {
                    self.menus = config.menus;
                    Arc::make_mut(&mut self.env).menus = Arc::new(self.menus.clone());
                }
            }
            Err(error) => tracing::warn!(
                %error,
                path = %config_dir.display(),
                "the menu config could not be reloaded"
            ),
        }
    }

    pub async fn run(
        mut self,
        commands: Receiver<MenuCommand>,
        events: impl Into<Emitter<MenuEvent>>,
    ) {
        let events = events.into();
        let (completions, completion_events) = async_channel::unbounded();
        let (activations, activation_events) = async_channel::unbounded::<Activation>();

        loop {
            tokio::select! {
                command = commands.recv() => {
                    match command {
                        Ok(command) => self.handle(command, &events, &completions, &activations).await,
                        Err(_) => break,
                    }
                }
                completion = completion_events.recv() => {
                    match completion {
                        Ok(completion) => self.complete(completion, &events, &activations),
                        Err(_) => break,
                    }
                }
                activation = activation_events.recv() => {
                    match activation {
                        Ok(activation) => self.finish_activation(activation, &events),
                        Err(_) => break,
                    }
                }
            }
        }
    }

    async fn handle(
        &mut self,
        command: MenuCommand,
        events: &Emitter<MenuEvent>,
        completions: &Sender<Completion>,
        activations: &Sender<Activation>,
    ) {
        match command {
            MenuCommand::Open(id) => self.open(id, events, completions).await,
            MenuCommand::Query { id, query } => self.query(id, query, events, completions),
            MenuCommand::Activate {
                id,
                generation,
                index,
                action,
            } => self.activate(id, generation, index, action, events, activations),
            MenuCommand::Reload(id) => self.reload(id, events, completions),
            MenuCommand::Close(id) => self.close(id, events),
        }
    }

    async fn open(
        &mut self,
        id: String,
        events: &Emitter<MenuEvent>,
        completions: &Sender<Completion>,
    ) {
        self.refresh_menus().await;
        self.remove_session(&id);

        let Some(def) = self.menus.get(&id).cloned() else {
            emit(
                events,
                MenuEvent::Failed {
                    id,
                    message: "no such menu".to_string(),
                },
            );
            return;
        };

        let source = match menu_source(
            &def.source,
            def.resolved_template(),
            def.action.is_some(),
            Arc::clone(&self.env),
        ) {
            Ok(source) => source,
            Err(error) => {
                emit(
                    events,
                    MenuEvent::Failed {
                        id,
                        message: error.to_string(),
                    },
                );
                return;
            }
        };

        let generation = 1;
        let client = def.source.resolved_search() == SearchMode::Client;
        let loading = client.then_some(generation);
        let request = if client {
            QueryRequest::LoadAll
        } else {
            QueryRequest::Query {
                query: String::new(),
                limit: def.source.resolved_limit(),
                debounce_ms: None,
            }
        };
        let task = spawn_task(
            &id,
            generation,
            request,
            Arc::clone(&source),
            completions.clone(),
        );

        self.sessions.insert(
            id.clone(),
            Session {
                def: def.clone(),
                source,
                client_cache: None,
                loading,
                last_results: Vec::new(),
                shown_generation: 0,
                query: String::new(),
                generation,
                settled_generation: 0,
                pending: None,
                task: Some(task),
            },
        );

        emit(
            events,
            MenuEvent::Opened {
                id,
                menu: Box::new(def),
            },
        );
    }

    fn query(
        &mut self,
        id: String,
        query: String,
        events: &Emitter<MenuEvent>,
        completions: &Sender<Completion>,
    ) {
        let Some(session) = self.sessions.get_mut(&id) else {
            return;
        };

        session.query = query.clone();
        session.generation += 1;
        let generation = session.generation;

        let limit = session.def.source.resolved_limit();
        match session.def.source.resolved_search() {
            SearchMode::Client => {
                let Some(cache) = session.client_cache.as_ref() else {
                    // The first load is still running. Its completion filters
                    // against the newest query.
                    return;
                };
                let items = cache.search(&query, limit);
                session.show(id, items, events);
            }
            SearchMode::Source => {
                if let Some(task) = session.task.take() {
                    task.abort();
                }
                session.task = Some(spawn_task(
                    &id,
                    generation,
                    QueryRequest::Query {
                        query,
                        limit,
                        debounce_ms: Some(session.def.source.resolved_debounce_ms()),
                    },
                    Arc::clone(&session.source),
                    completions.clone(),
                ));
            }
        }
    }

    fn complete(
        &mut self,
        completion: Completion,
        events: &Emitter<MenuEvent>,
        activations: &Sender<Activation>,
    ) {
        let Some(session) = self.sessions.get_mut(&completion.id) else {
            return;
        };

        // A client-search load answers every query typed while it ran. A
        // source search only answers its own query.
        let client = session.def.source.resolved_search() == SearchMode::Client;
        let current = if client {
            session.loading == Some(completion.generation)
        } else {
            completion.generation == session.generation
        };
        if !current {
            return;
        }
        session.loading = None;

        let id = completion.id;
        match completion.result {
            Ok(loaded) => {
                let limit = session.def.source.resolved_limit();
                let items = if client {
                    let index = match loaded {
                        Loaded::Index(index) => index,
                        Loaded::Items(mut items) => {
                            dedupe_ids(&mut items);
                            Arc::new(SearchIndex::new(items))
                        }
                    };
                    // The cache keeps every item so a search can reach past
                    // the limit. Only the filtered list sent to the UI is
                    // capped.
                    let found = index.search(&session.query, limit);
                    session.client_cache = Some(index);
                    found
                } else {
                    let mut items = match loaded {
                        Loaded::Items(items) => items,
                        Loaded::Index(index) => index.items().to_vec(),
                    };
                    dedupe_ids(&mut items);
                    items.truncate(limit);
                    items
                };
                session.show(id.clone(), items, events);
            }
            Err(error) => {
                session.settled_generation = session.generation;
                emit(
                    events,
                    MenuEvent::Failed {
                        id: id.clone(),
                        message: error.to_string(),
                    },
                );
                if session.last_results.is_empty() {
                    session.pending = None;
                }
            }
        }

        if let Some(pending) = session.pending.take() {
            self.launch(id, 0, pending.action, events, activations);
        }
    }

    fn reload(
        &mut self,
        id: String,
        _events: &Emitter<MenuEvent>,
        completions: &Sender<Completion>,
    ) {
        let Some(session) = self.sessions.get_mut(&id) else {
            return;
        };

        if let Some(task) = session.task.take() {
            task.abort();
        }
        session.generation += 1;
        session.client_cache = None;
        session.source.reset();

        let generation = session.generation;
        let request = match session.def.source.resolved_search() {
            SearchMode::Client => {
                session.loading = Some(generation);
                QueryRequest::LoadAll
            }
            SearchMode::Source => QueryRequest::Query {
                query: session.query.clone(),
                limit: session.def.source.resolved_limit(),
                debounce_ms: None,
            },
        };
        session.task = Some(spawn_task(
            &id,
            generation,
            request,
            Arc::clone(&session.source),
            completions.clone(),
        ));
    }

    /// Activates the item at `index` of the list the UI showed as
    /// `generation`.
    ///
    /// While a newer query runs, the top item waits for its results: Enter
    /// right after typing means the best match for the full query, and the UI
    /// selects the top item of every new list. Any other row is the item the
    /// user saw, so it runs at once. A list the UI no longer shows is refused,
    /// because its index would point at another item.
    fn activate(
        &mut self,
        id: String,
        generation: u64,
        index: usize,
        action: Option<String>,
        events: &Emitter<MenuEvent>,
        activations: &Sender<Activation>,
    ) {
        let Some(session) = self.sessions.get_mut(&id) else {
            return;
        };

        if !session.settled() && index == 0 {
            session.pending = Some(PendingActivation { action });
            return;
        }
        if generation != session.shown_generation {
            emit(
                events,
                MenuEvent::ActionFailed {
                    id,
                    message: "the results changed before the item was chosen".to_string(),
                },
            );
            return;
        }

        self.launch(id, index, action, events, activations);
    }

    fn launch(
        &mut self,
        id: String,
        index: usize,
        action_name: Option<String>,
        events: &Emitter<MenuEvent>,
        activations: &Sender<Activation>,
    ) {
        let Some(session) = self.sessions.get(&id) else {
            return;
        };
        let Some(item) = session.last_results.get(index).cloned() else {
            emit(
                events,
                MenuEvent::ActionFailed {
                    id,
                    message: "there is no item to activate".to_string(),
                },
            );
            return;
        };

        if let ItemState::Disabled { reason } = &item.state {
            emit(
                events,
                MenuEvent::ActionFailed {
                    id,
                    message: reason.clone(),
                },
            );
            return;
        }

        let Some(action) = session.def.action_named(&item, action_name.as_deref()) else {
            let message = match action_name.as_deref() {
                Some(name) => format!("no action named {name:?}"),
                None => "the item has no action".to_string(),
            };
            emit(events, MenuEvent::ActionFailed { id, message });
            return;
        };

        let argv = match action_argv(&session.def, &action, &item, &session.query) {
            Ok(argv) => argv,
            Err(message) => {
                emit(events, MenuEvent::ActionFailed { id, message });
                return;
            }
        };
        let after = if action.keep_open {
            After::None
        } else {
            action.after
        };

        // A launch can block for a moment while a wrapper reports a setup
        // error, so it runs on its own thread and posts the outcome back here.
        let sender = activations.clone();
        let launch = action.launch;
        let source = session.source.clone();
        std::thread::spawn(move || {
            let result = spawn_action(&argv, launch);
            let _ = sender.send_blocking(Activation {
                id,
                after,
                item,
                source,
                result,
            });
        });
    }

    fn finish_activation(&mut self, activation: Activation, events: &Emitter<MenuEvent>) {
        let open = self.sessions.contains_key(&activation.id);

        match activation.result {
            Ok(()) => {
                activation.source.record_use(&activation.item);
                if open {
                    emit(
                        events,
                        MenuEvent::ActionDone {
                            id: activation.id,
                            after: activation.after,
                        },
                    )
                }
            }
            Err(error) => {
                if open {
                    emit(
                        events,
                        MenuEvent::ActionFailed {
                            id: activation.id,
                            message: error.to_string(),
                        },
                    )
                }
            }
        }
    }

    fn close(&mut self, id: String, events: &Emitter<MenuEvent>) {
        self.remove_session(&id);
        emit(events, MenuEvent::Closed { id });
    }

    fn remove_session(&mut self, id: &str) -> bool {
        match self.sessions.remove(id) {
            Some(mut session) => {
                if let Some(task) = session.task.take() {
                    task.abort();
                }
                true
            }
            None => false,
        }
    }
}

fn spawn_task(
    id: &str,
    generation: u64,
    request: QueryRequest,
    source: Arc<dyn MenuSource>,
    completions: Sender<Completion>,
) -> JoinHandle<()> {
    let id = id.to_string();
    tokio::spawn(async move {
        let result = match request {
            QueryRequest::LoadAll => match source.shared_index().await {
                Ok(Some(index)) => Ok(Loaded::Index(index)),
                Ok(None) => source.query("").await.map(Loaded::Items),
                Err(error) => Err(error),
            },
            QueryRequest::Query {
                query,
                limit,
                debounce_ms,
            } => {
                if let Some(debounce_ms) = debounce_ms {
                    tokio::time::sleep(Duration::from_millis(debounce_ms)).await;
                }
                source.query_limited(&query, limit).await.map(Loaded::Items)
            }
        };
        let _ = completions
            .send(Completion {
                id,
                generation,
                result,
            })
            .await;
    })
}

fn action_argv(
    def: &MenuDef,
    action: &crate::menu::model::ActionDef,
    item: &MenuItem,
    query: &str,
) -> Result<Vec<String>, String> {
    let argv = expand_argv(&action.command, item, query);
    if !action.terminal {
        return Ok(argv);
    }

    let Some(terminal) = def.terminal.as_ref() else {
        return Err("the action needs a terminal and the menu has none".to_string());
    };

    let mut wrapped = Vec::with_capacity(terminal.command.len() + argv.len());
    wrapped.extend(terminal.command.iter().cloned());
    wrapped.extend(argv);
    Ok(wrapped)
}

fn emit(events: &Emitter<MenuEvent>, event: MenuEvent) {
    if events.try_send(event).is_err() {
        tracing::debug!("a menu event was not delivered");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::Event;

    fn static_menu() -> MenuDef {
        toml::from_str(
            r#"
            title = "Power"

            [view]
            type = "list"

            [source]
            type = "builtin"
            name = "static"
            search = "client"

            [[source.options.items]]
            id = "lock"
            name = "Lock"
            action = { command = ["true"] }

            [[source.options.items]]
            id = "reboot"
            name = "Reboot"
            action = { command = ["true"] }
            "#,
        )
        .unwrap()
    }

    fn service() -> MenuService {
        let mut menus = BTreeMap::new();
        menus.insert("power".to_string(), static_menu());
        MenuService::new(MenuServiceConfig {
            menus: Some(menus),
            paths: None,
        })
    }

    fn menu_file(title: &str, id: &str) -> String {
        format!(
            r#"
schema = 1

[menu.{id}]
title = "{title}"

[menu.{id}.source]
type = "builtin"
name = "static"
"#
        )
    }

    fn service_with_paths(config_dir: std::path::PathBuf) -> MenuService {
        let root = config_dir.parent().unwrap().to_path_buf();
        let paths = NoshPaths {
            config_dir,
            data_dir: root.join("data"),
            cache_dir: root.join("cache"),
            state_dir: root.join("state"),
            runtime_dir: None,
        };
        MenuService::new(MenuServiceConfig {
            menus: None,
            paths: Some(paths),
        })
    }

    #[tokio::test]
    async fn opening_reloads_the_menu_file() {
        let directory = tempfile::tempdir().unwrap();
        let config_dir = directory.path().join("nosh");
        std::fs::create_dir_all(&config_dir).unwrap();
        std::fs::write(config_dir.join("menus.toml"), menu_file("First", "first")).unwrap();

        let mut service = service_with_paths(config_dir.clone());
        assert!(!service.menus.contains_key("first"));

        service.refresh_menus().await;
        assert!(service.menus.contains_key("first"));

        std::fs::write(config_dir.join("menus.toml"), menu_file("Second", "second")).unwrap();
        service.refresh_menus().await;
        assert!(service.menus.contains_key("second"));
        assert!(!service.menus.contains_key("first"));
    }

    #[tokio::test]
    async fn a_broken_menu_file_keeps_the_previous_menus() {
        let directory = tempfile::tempdir().unwrap();
        let config_dir = directory.path().join("nosh");
        std::fs::create_dir_all(&config_dir).unwrap();
        std::fs::write(config_dir.join("menus.toml"), menu_file("First", "first")).unwrap();

        let mut service = service_with_paths(config_dir.clone());
        service.refresh_menus().await;
        assert!(service.menus.contains_key("first"));

        std::fs::write(config_dir.join("menus.toml"), "not toml").unwrap();
        service.refresh_menus().await;
        assert!(service.menus.contains_key("first"));
    }

    #[tokio::test]
    async fn a_config_without_menus_stays_empty() {
        let directory = tempfile::tempdir().unwrap();
        let config_dir = directory.path().join("nosh");
        std::fs::create_dir_all(&config_dir).unwrap();
        std::fs::write(config_dir.join("menus.toml"), "schema = 1\n").unwrap();

        let menus = load_menu_config(&config_dir).unwrap().menus;
        let mut service = MenuService::new(MenuServiceConfig {
            menus: Some(menus),
            paths: None,
        });
        assert!(service.menus.is_empty());

        service.config_dir = Some(config_dir);
        service.refresh_menus().await;
        assert!(service.menus.is_empty());
    }

    #[test]
    fn terminal_actions_put_the_wrapper_first() {
        let menu: MenuDef = toml::from_str(
            r#"
            title = "Power"

            [source]
            type = "builtin"
            name = "static"

            [terminal]
            command = ["kitty", "--"]
            "#,
        )
        .unwrap();
        let action: crate::menu::model::ActionDef = toml::from_str(
            r#"
            command = ["nvim", "{item.path}"]
            terminal = true
            "#,
        )
        .unwrap();
        let mut item = MenuItem::new("id", "Name");
        item.fields.insert(
            "path".to_string(),
            crate::menu::model::MenuValue::String("/tmp/x".to_string()),
        );

        assert_eq!(
            action_argv(&menu, &action, &item, "").unwrap(),
            vec!["kitty", "--", "nvim", "/tmp/x"]
        );
    }

    #[test]
    fn a_terminal_action_without_a_wrapper_fails() {
        let menu = static_menu();
        let action: crate::menu::model::ActionDef = toml::from_str(
            r#"
            command = ["nvim"]
            terminal = true
            "#,
        )
        .unwrap();
        let item = MenuItem::new("id", "Name");

        assert!(action_argv(&menu, &action, &item, "").is_err());
    }

    #[tokio::test]
    async fn open_emits_the_definition_and_results() {
        let (command_sender, command_receiver) = async_channel::unbounded();
        let (event_sender, event_receiver) = async_channel::unbounded();

        tokio::spawn(service().run(command_receiver, event_sender));
        command_sender
            .send(MenuCommand::Open("power".to_string()))
            .await
            .unwrap();

        let opened = event_receiver.recv().await.unwrap();
        assert!(matches!(opened, Event::Menu(MenuEvent::Opened { .. })));

        let results = event_receiver.recv().await.unwrap();
        match results {
            Event::Menu(MenuEvent::Results { items, .. }) => {
                assert_eq!(items.len(), 2);
                assert_eq!(items[0].name, "Lock");
            }
            other => panic!("expected results, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn client_search_filters_without_another_source_call() {
        let (command_sender, command_receiver) = async_channel::unbounded();
        let (event_sender, event_receiver) = async_channel::unbounded();

        tokio::spawn(service().run(command_receiver, event_sender));
        command_sender
            .send(MenuCommand::Open("power".to_string()))
            .await
            .unwrap();
        let _ = event_receiver.recv().await.unwrap();
        let _ = event_receiver.recv().await.unwrap();

        command_sender
            .send(MenuCommand::Query {
                id: "power".to_string(),
                query: "reb".to_string(),
            })
            .await
            .unwrap();

        match event_receiver.recv().await.unwrap() {
            Event::Menu(MenuEvent::Results {
                items, generation, ..
            }) => {
                assert_eq!(items.len(), 1);
                assert_eq!(items[0].name, "Reboot");
                assert_eq!(generation, 2);
            }
            other => panic!("expected results, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn client_search_reaches_items_past_the_limit() {
        let menu: MenuDef = toml::from_str(
            r#"
            title = "Many"

            [source]
            type = "builtin"
            name = "static"
            search = "client"
            limit = 2

            [[source.options.items]]
            id = "alpha"
            name = "Alpha"

            [[source.options.items]]
            id = "beta"
            name = "Beta"

            [[source.options.items]]
            id = "gamma"
            name = "Gamma"
            "#,
        )
        .unwrap();
        let mut menus = BTreeMap::new();
        menus.insert("many".to_string(), menu);
        let service = MenuService::new(MenuServiceConfig {
            menus: Some(menus),
            paths: None,
        });

        let (command_sender, command_receiver) = async_channel::unbounded();
        let (event_sender, event_receiver) = async_channel::unbounded();
        tokio::spawn(service.run(command_receiver, event_sender));
        command_sender
            .send(MenuCommand::Open("many".to_string()))
            .await
            .unwrap();
        let _ = event_receiver.recv().await.unwrap();
        match event_receiver.recv().await.unwrap() {
            Event::Menu(MenuEvent::Results { items, .. }) => assert_eq!(items.len(), 2),
            other => panic!("expected results, got {other:?}"),
        }

        command_sender
            .send(MenuCommand::Query {
                id: "many".to_string(),
                query: "gamma".to_string(),
            })
            .await
            .unwrap();
        match event_receiver.recv().await.unwrap() {
            Event::Menu(MenuEvent::Results { items, .. }) => {
                assert_eq!(items.len(), 1);
                assert_eq!(items[0].name, "Gamma");
            }
            other => panic!("expected results, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn enter_before_the_first_results_waits_for_them() {
        let (command_sender, command_receiver) = async_channel::unbounded();
        let (event_sender, event_receiver) = async_channel::unbounded();

        tokio::spawn(service().run(command_receiver, event_sender));
        command_sender
            .send(MenuCommand::Open("power".to_string()))
            .await
            .unwrap();
        command_sender
            .send(MenuCommand::Activate {
                id: "power".to_string(),
                generation: 0,
                index: 0,
                action: None,
            })
            .await
            .unwrap();

        let mut saw_results = false;
        loop {
            match event_receiver.recv().await.unwrap() {
                Event::Menu(MenuEvent::Opened { .. }) => {}
                Event::Menu(MenuEvent::Results { .. }) => saw_results = true,
                Event::Menu(MenuEvent::ActionDone { .. }) => break,
                other => panic!("expected the action to run, got {other:?}"),
            }
        }
        assert!(saw_results);
    }

    #[tokio::test]
    async fn a_row_of_an_older_list_is_refused() {
        let (command_sender, command_receiver) = async_channel::unbounded();
        let (event_sender, event_receiver) = async_channel::unbounded();

        tokio::spawn(service().run(command_receiver, event_sender));
        command_sender
            .send(MenuCommand::Open("power".to_string()))
            .await
            .unwrap();
        let _ = event_receiver.recv().await.unwrap();
        let _ = event_receiver.recv().await.unwrap();
        command_sender
            .send(MenuCommand::Query {
                id: "power".to_string(),
                query: "reb".to_string(),
            })
            .await
            .unwrap();
        let _ = event_receiver.recv().await.unwrap();

        command_sender
            .send(MenuCommand::Activate {
                id: "power".to_string(),
                generation: 1,
                index: 1,
                action: None,
            })
            .await
            .unwrap();
        assert!(matches!(
            event_receiver.recv().await.unwrap(),
            Event::Menu(MenuEvent::ActionFailed { .. })
        ));
    }

    #[tokio::test]
    async fn unknown_menus_fail_without_panicking() {
        let (command_sender, command_receiver) = async_channel::unbounded();
        let (event_sender, event_receiver) = async_channel::unbounded();

        tokio::spawn(service().run(command_receiver, event_sender));
        command_sender
            .send(MenuCommand::Open("nope".to_string()))
            .await
            .unwrap();

        assert!(matches!(
            event_receiver.recv().await.unwrap(),
            Event::Menu(MenuEvent::Failed { .. })
        ));
        command_sender
            .send(MenuCommand::Close("nope".to_string()))
            .await
            .unwrap();
        assert!(matches!(
            event_receiver.recv().await.unwrap(),
            Event::Menu(MenuEvent::Closed { .. })
        ));
    }
}
