// Language: en-GB
use crate::subtitle_providers::{
    self as providers, AuthMode, GenericMapping, ProviderConfig, ProviderEvent, ProviderKind,
    ProviderSecrets, ProviderStore,
};
use crate::themes::Checkbox;
use eframe::egui;
use std::sync::mpsc::{Receiver, TryRecvError};

pub struct ProviderSettingsUi {
    pub store: ProviderStore,
    selected: usize,
    draft: Option<ProviderConfig>,
    new_provider: bool,
    secrets: ProviderSecrets,
    mapping_json: String,
    host_text: String,
    status: String,
    error: bool,
    pending: Option<Receiver<ProviderEvent>>,
    delete_confirmation: bool,
    dirty: bool,
    close_confirmation: bool,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CloseAction {
    Allow,
    Wait,
    KeepEditing,
}
impl Default for ProviderSettingsUi {
    fn default() -> Self {
        Self::from_store(ProviderStore::load_default())
    }
}
impl ProviderSettingsUi {
    fn from_store(store: ProviderStore) -> Self {
        let status = store.warning.clone().unwrap_or_default();
        let error = store.warning.is_some();
        let mapping_json = store
            .configs
            .first()
            .map(|c| serde_json::to_string_pretty(&c.mapping).unwrap_or_default())
            .unwrap_or_default();
        let host_text = store
            .configs
            .first()
            .map(|c| c.download_hosts.join("\n"))
            .unwrap_or_default();
        let draft = store.configs.first().cloned();
        Self {
            store,
            selected: 0,
            draft,
            new_provider: false,
            secrets: ProviderSecrets::default(),
            mapping_json,
            host_text,
            status,
            error,
            pending: None,
            delete_confirmation: false,
            dirty: false,
            close_confirmation: false,
        }
    }
    pub fn configs(&self) -> &[ProviderConfig] {
        if self.store.warning.is_some() {
            &[]
        } else {
            &self.store.configs
        }
    }
    fn reload_from(&mut self, store: ProviderStore) {
        if self.has_unsaved_changes()
            && let Some(reason) = &store.warning
        {
            self.finish(
                Err(format!(
                    "Could not reload providers. Your draft is still open. {reason}"
                )),
                "",
            );
            return;
        }
        let selected = self.store.configs.get(self.selected).and_then(|previous| {
            store
                .configs
                .iter()
                .position(|config| config.id == previous.id)
        });
        *self = Self::from_store(store);
        if let Some(index) = selected {
            self.selected = index;
            self.load_selection();
        }
    }
    fn reload_button(&mut self, ui: &mut egui::Ui) {
        let label = if self.has_unsaved_changes() {
            "Discard Draft & Reload Providers"
        } else {
            "Reload Saved Providers"
        };
        if ui
            .add_enabled(self.pending.is_none(), egui::Button::new(label))
            .clicked()
        {
            self.reload_from(ProviderStore::load_default());
        }
    }
    pub fn has_unsaved_changes(&self) -> bool {
        self.dirty || !self.secrets.is_empty()
    }
    pub fn close_pending(&self) -> bool {
        self.close_confirmation
    }
    fn select(&mut self, index: usize) -> Result<(), String> {
        if index == self.selected {
            return Ok(());
        }
        if self.has_unsaved_changes() {
            return Err(
                "Save or discard the current provider changes before changing providers.".into(),
            );
        }
        if index >= self.store.configs.len() {
            return Err("The selected provider is unavailable.".into());
        }
        self.selected = index;
        self.load_selection();
        Ok(())
    }
    pub fn show(&mut self, ui: &mut egui::Ui) {
        self.poll();
        if let Some(reason) = self.store.warning.clone() {
            ui.colored_label(
                ui.visuals().warn_fg_color,
                format!("Saved provider settings could not be opened. {reason}"),
            );
            ui.label("Restore or correct the settings file, then reload your saved providers.");
            ui.horizontal_wrapped(|ui| {
                self.reload_button(ui);
                if let Ok(path) = providers::provider_path()
                    && ui.button("Copy Settings File Path").clicked()
                {
                    ui.ctx().copy_text(path.display().to_string());
                }
            });
            return;
        }
        egui::CollapsingHeader::new("Provider Requirements & Data Sharing").open(crate::settings_browser::reveal(ui,"Provider Requirements & Data Sharing"))
            .default_open(false)
            .show(ui, |ui| {
                ui.label("A documented JSON REST API is required. A normal website or anime catalogue cannot be searched by entering its homepage address.");
                ui.label("Searches send the title, language, episode details and optional video fingerprint to the selected provider. Videos are never uploaded. Authentication occurs only for Search, Download or Test Connection; sign-in does not occur on app launch.");
            });
        ui.add_space(8.0);
        let busy = self.pending.is_some();
        ui.add_enabled_ui(!busy,|ui| {
            ui.horizontal_wrapped(|ui| {
                if ui.button("Add OpenSubtitles").clicked(){self.add(ProviderConfig::default());}
                if ui.button("Add Custom Provider").clicked(){self.add(ProviderConfig::generic());}
                ui.label(format!("{} configured",self.store.configs.len()));
            });
            if self.store.configs.is_empty(){ui.label("Add a provider to configure subtitle searching.");return;}
            self.selected=self.selected.min(self.store.configs.len()-1);
            let mut requested=self.selected;
            egui::ComboBox::from_id_salt("subtitle_provider_selection").selected_text(&self.store.configs[self.selected].name).show_ui(ui,|ui|{for(index,config)in self.store.configs.iter().enumerate(){ui.selectable_value(&mut requested,index,&config.name);}});
            if requested!=self.selected {let result=self.select(requested);if let Err(error)=result{self.finish(Err(error),"");}}
            ui.add_space(8.0);
            let Some(config)=self.draft.as_mut() else{return;};
            let mut changed=false;
            egui::CollapsingHeader::new("Provider Connection").open(crate::settings_browser::reveal(ui,"Provider Connection"))
                .default_open(true)
                .show(ui, |ui| {
            ui.horizontal_wrapped(|ui|{changed|=ui.add(Checkbox::new(&mut config.enabled,"Enabled")).changed();let caption=ui.label("Name");changed|=ui.add(egui::TextEdit::singleline(&mut config.name).char_limit(100).desired_width(220.0)).labelled_by(caption.id).changed();});
            ui.weak(if config.kind==ProviderKind::OpenSubtitles{"OpenSubtitles REST API"}else{"Custom JSON API"})
                .on_hover_text(if config.kind==ProviderKind::OpenSubtitles{"An API key is required. Account login is optional and provider download allowances apply."}else{"Configure the result mapping from the provider’s documentation. HTML scraping, CAPTCHA and browser-account cookies are unsupported."});
            crate::ui_help::responsive_form(ui,"subtitle_provider_connection",&["Base HTTPS Address","Search Endpoint","Download Endpoint","Connection Test Endpoint","Default Languages"],430.0,|ui,stacked,field_width| {
                let caption=ui.label("Base HTTPS Address");changed|=ui.add(egui::TextEdit::singleline(&mut config.base_url).desired_width(field_width)).labelled_by(caption.id).changed();crate::ui_help::form_row_end(ui,stacked);
                let caption=ui.label("Search Endpoint");changed|=ui.add(egui::TextEdit::singleline(&mut config.search_endpoint).desired_width(field_width)).labelled_by(caption.id).changed();crate::ui_help::form_row_end(ui,stacked);
                if config.kind==ProviderKind::OpenSubtitles{let caption=ui.label("Download Endpoint");changed|=ui.add(egui::TextEdit::singleline(&mut config.download_endpoint).desired_width(field_width)).labelled_by(caption.id).changed();crate::ui_help::form_row_end(ui,stacked);}
                let caption=ui.label("Connection Test Endpoint");changed|=ui.add(egui::TextEdit::singleline(&mut config.connection_endpoint).desired_width(field_width)).labelled_by(caption.id).on_hover_text("A read-only endpoint that returns JSON. Leave blank to test the search endpoint.").changed();crate::ui_help::form_row_end(ui,stacked);
                let caption=ui.label("Default Languages");changed|=ui.add(egui::TextEdit::singleline(&mut config.languages).desired_width(field_width)).labelled_by(caption.id).on_hover_text("Provider language codes separated by commas, for example en,ja.").changed();crate::ui_help::form_row_end(ui,stacked);
            });
            if config.kind==ProviderKind::GenericJson {
                ui.horizontal_wrapped(|ui|{ui.label("Authentication");egui::ComboBox::from_id_salt("subtitle_provider_auth").selected_text(auth_label(config.auth)).show_ui(ui,|ui|{for mode in [AuthMode::None,AuthMode::ApiKey,AuthMode::Bearer,AuthMode::Basic,AuthMode::LoginToken]{changed|=ui.selectable_value(&mut config.auth,mode,auth_label(mode)).changed();}});});
            }
                });
            ui.collapsing("Download Hosts And Advanced JSON Mapping",|ui|{
                ui.label("Allowed subtitle-download hosts: exact host names, one per line. Authentication headers are never forwarded to download servers; cross-host redirects are refused.");
                changed|=ui.add(egui::TextEdit::multiline(&mut self.host_text).desired_rows(3).desired_width(f32::INFINITY)).changed();
                if config.kind==ProviderKind::GenericJson {
                    ui.label("Use JSON pointers for the result list and each field. Query placeholders: {query}, {language}, {season}, {episode}, {hash}. A download_url_template may contain {id}.");
                    ui.label("Keep credentials in the masked controls below. Header placeholders {api_key} and {bearer_token} read values from the secure vault. Never place secrets in query parameters or URLs.");
                    changed|=ui.add(egui::TextEdit::multiline(&mut self.mapping_json).code_editor().desired_rows(13).desired_width(f32::INFINITY)).changed();
                }
            });
            ui.add_space(8.0);
            let stored=providers::has_credentials(config);
            let mut save_credentials=false;
            let mut delete_credentials=false;
            egui::CollapsingHeader::new("Credentials").open(crate::settings_browser::reveal(ui,"Credentials"))
                .id_salt("subtitle-provider-credentials")
                .default_open(false)
                .show(ui, |ui| {
            ui.weak(if stored{"Saved securely in Windows Credential Manager"}else{"No saved credentials"})
                .on_hover_text("Credentials are encrypted by Windows Credential Manager for the current Windows account. All account fields are masked and excluded from application preferences and request errors. Changing a provider host requires saving its credentials again.");
            crate::ui_help::info(ui,"provider-credential-help","Enter a complete replacement and save before searching or testing the connection.\nSaved credentials are held in Windows Credential Manager and excluded from app preferences.");
            changed|=credential_fields(ui,config,&mut self.secrets);
            ui.horizontal_wrapped(|ui| {
                save_credentials=ui.add_enabled(!self.secrets.is_empty(),egui::Button::new("Save / Update Credentials")).clicked();
                delete_credentials=ui.add_enabled(stored,egui::Button::new("Delete Saved Credentials")).clicked();
            });
                });
            self.dirty|=changed;
            ui.add_space(8.0);
            ui.horizontal_wrapped(|ui|{
                if ui.button("Save Provider Settings").clicked(){let result=self.save_settings();self.finish(result,"Provider settings saved. Credentials were not changed.");}
                if ui.add_enabled(self.has_unsaved_changes(),egui::Button::new("Discard Changes")).clicked(){self.discard_changes();self.status="Unsaved provider changes discarded.".into();self.error=false;}
                if ui.button("Test Connection").clicked(){match self.prepared_config(){Ok(config)=>{self.pending=Some(providers::spawn_test(config));self.status="Testing the secure connection…".into();self.error=false;},Err(error)=>self.finish(Err(error),"")}}
            });
            if save_credentials{let result=self.save_settings().and_then(|_|self.save_credentials());let saved=result.is_ok();self.finish(result,"Credentials saved securely for this provider connection.");if saved{self.secrets=ProviderSecrets::default();}}
            if delete_credentials{let result=self.store.change_credentials(||self.delete_saved_credentials_using(providers::delete_credentials));self.finish(result,"Saved credentials removed from Windows Credential Manager. Any unsaved replacement remains available.");}
            egui::CollapsingHeader::new("Provider Removal").open(crate::settings_browser::reveal(ui,"Provider Removal"))
                .default_open(false)
                .show(ui, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        if ui.button("Remove Provider").clicked() {
                            self.delete_confirmation = true;
                        }
                        if self.delete_confirmation {
                            ui.label("Remove this provider and its secure credentials?");
                            if ui.button("Confirm Removal").clicked() {
                                self.remove_selected();
                            }
                            if ui.button("Cancel").clicked() {
                                self.delete_confirmation = false;
                            }
                        }
                    });
                });
            if self.dirty{ui.label("Provider changes have not yet been saved.");}
            if !self.secrets.is_empty(){ui.label("A masked credential replacement has not yet been saved. Save or discard it before changing providers.");}
        });
        if self.pending.is_some() {
            ui.horizontal(|ui| {
                crate::pixel_activity::show(ui);
                ui.label("Connecting securely…");
            });
            ui.ctx()
                .request_repaint_after(std::time::Duration::from_millis(100));
        }
        if !self.status.is_empty() {
            ui.add_space(8.0);
            let colour = if self.error {
                ui.visuals().error_fg_color
            } else {
                ui.visuals().text_color()
            };
            ui.colored_label(colour, &self.status);
            if self.error {
                self.reload_button(ui);
            }
        }
    }
    fn prepared_config(&self) -> Result<ProviderConfig, String> {
        let mut config = self.draft.clone().ok_or("Choose a provider first.")?;
        config.download_hosts = self
            .host_text
            .lines()
            .map(str::trim)
            .filter(|host| !host.is_empty())
            .map(str::to_owned)
            .collect();
        if config.kind == ProviderKind::GenericJson {
            config.mapping = serde_json::from_str::<GenericMapping>(&self.mapping_json)
                .map_err(|_| "The advanced mapping is not valid JSON. Correct it before saving.")?;
        }
        config.validate()?;
        Ok(config)
    }
    fn save_settings_using(
        &mut self,
        persist: impl FnOnce(&mut ProviderStore) -> Result<(), String>,
    ) -> Result<(), String> {
        let config = self.prepared_config()?;
        let mut updated = self.store.clone();
        *updated
            .configs
            .get_mut(self.selected)
            .ok_or("Choose a provider first.")? = config.clone();
        persist(&mut updated)?;
        self.store = updated;
        self.draft = Some(config);
        self.dirty = false;
        self.new_provider = false;
        Ok(())
    }
    fn save_settings(&mut self) -> Result<(), String> {
        self.save_settings_using(ProviderStore::save)
    }
    fn save_credentials(&mut self) -> Result<(), String> {
        let config = self
            .store
            .configs
            .get(self.selected)
            .ok_or("Choose a provider first.")?;
        self.store
            .change_credentials(|| providers::save_credentials(config, &mut self.secrets))
    }
    fn discard_changes(&mut self) {
        if self.new_provider && self.selected < self.store.configs.len() {
            self.store.configs.remove(self.selected);
            self.selected = self.selected.saturating_sub(1);
        }
        self.load_selection();
    }
    pub fn close_guard(&mut self, ctx: &egui::Context, requested: bool) -> CloseAction {
        self.poll();
        if requested && self.has_unsaved_changes() {
            self.close_confirmation = true;
        }
        if !self.close_confirmation {
            return CloseAction::Allow;
        }
        ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
        if self.pending.is_some() {
            ctx.request_repaint_after(std::time::Duration::from_millis(100));
        }
        let mut action = CloseAction::Wait;
        egui::Modal::new(egui::Id::new("unsaved-provider-close")).show(ctx, |ui| {
            ui.set_max_width(480.0);
            ui.heading("Unsaved Provider Changes");
            ui.label("Provider settings or masked credentials have unsaved changes.");
            let label = if self.secrets.is_empty() {
                "Save Settings And Close"
            } else {
                "Save Settings & Credentials And Close"
            };
            if ui
                .add_enabled(self.pending.is_none(), egui::Button::new(label))
                .clicked()
            {
                let result = self.save_settings().and_then(|_| {
                    if self.secrets.is_empty() {
                        Ok(())
                    } else {
                        self.save_credentials()
                    }
                });
                if result.is_ok() {
                    self.secrets = ProviderSecrets::default();
                    self.close_confirmation = false;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                } else {
                    self.finish(result, "");
                }
            }
            if ui.button("Discard Draft And Close").clicked() {
                self.discard_changes();
                self.close_confirmation = false;
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
            if ui.button("Keep Editing").clicked() {
                self.close_confirmation = false;
                action = CloseAction::KeepEditing;
            }
            if self.error {
                ui.colored_label(ui.visuals().error_fg_color, &self.status);
            }
            if self.pending.is_some() {
                ui.label("Waiting for the connection test to finish.");
            }
        });
        action
    }
    fn delete_saved_credentials_using(
        &self,
        delete: impl FnOnce(&ProviderConfig) -> Result<(), String>,
    ) -> Result<(), String> {
        delete(
            self.store
                .configs
                .get(self.selected)
                .ok_or("Choose a provider first.")?,
        )
    }
    fn finish(&mut self, result: Result<(), String>, success: &str) {
        match result {
            Ok(()) => {
                self.status = success.into();
                self.error = false;
            }
            Err(error) => {
                self.status = error;
                self.error = true;
            }
        }
    }
    fn load_selection(&mut self) {
        self.secrets = ProviderSecrets::default();
        self.delete_confirmation = false;
        self.dirty = false;
        self.new_provider = false;
        self.draft = self.store.configs.get(self.selected).cloned();
        if let Some(config) = self.store.configs.get(self.selected) {
            self.mapping_json = serde_json::to_string_pretty(&config.mapping).unwrap_or_default();
            self.host_text = config.download_hosts.join("\n");
        }
    }
    fn add(&mut self, config: ProviderConfig) {
        if self.has_unsaved_changes() {
            self.finish(
                Err(
                    "Save or discard the current provider changes before adding a provider.".into(),
                ),
                "",
            );
            return;
        }
        if self.store.configs.len() >= 30 {
            self.finish(
                Err("A maximum of thirty providers can be configured.".into()),
                "",
            );
            return;
        }
        self.store.configs.push(config);
        self.selected = self.store.configs.len() - 1;
        self.load_selection();
        self.dirty = true;
        self.new_provider = true;
    }
    fn remove_selected(&mut self) {
        if self.has_unsaved_changes() {
            self.finish(
                Err(
                    "Save or discard the current provider changes before removing a provider."
                        .into(),
                ),
                "",
            );
            return;
        }
        let result = self.remove_using(ProviderStore::save_removing);
        self.finish(result, "Provider and secure credentials removed.");
    }
    fn remove_using(
        &mut self,
        persist_removal: impl FnOnce(&mut ProviderStore, &ProviderConfig) -> Result<(), String>,
    ) -> Result<(), String> {
        let config = self
            .store
            .configs
            .get(self.selected)
            .ok_or("Choose a provider first.")?;
        let mut updated = self.store.clone();
        updated.configs.remove(self.selected);
        persist_removal(&mut updated, config)?;
        self.store = updated;
        self.selected = self.selected.saturating_sub(1);
        self.load_selection();
        Ok(())
    }
    fn poll(&mut self) {
        let event = self.pending.as_ref().map(|receiver| receiver.try_recv());
        match event {
            Some(Ok(ProviderEvent::Connection(result))) => {
                self.pending = None;
                match result {
                    Ok(message) => {
                        self.status = message;
                        self.error = false;
                    }
                    Err(error) => {
                        self.status = error;
                        self.error = true;
                    }
                }
            }
            Some(Err(TryRecvError::Disconnected)) => {
                self.pending = None;
                self.status =
                    "The connection test ended before returning a result. Please try again.".into();
                self.error = true;
            }
            _ => {}
        }
    }
}
fn credential_fields(
    ui: &mut egui::Ui,
    config: &mut ProviderConfig,
    secrets: &mut ProviderSecrets,
) -> bool {
    let mut changed = false;
    crate::ui_help::responsive_form(
        ui,
        "subtitle_provider_credentials",
        &[
            "API Key",
            "API Key Header",
            "Username",
            "Password",
            "Bearer Token",
            "Login Endpoint",
        ],
        360.0,
        |ui, stacked, field_width| {
            if config.kind == ProviderKind::OpenSubtitles
                || config.kind == ProviderKind::GenericJson
            {
                let caption = ui.label("API Key");
                ui.add(
                    egui::TextEdit::singleline(&mut secrets.api_key)
                        .password(true)
                        .desired_width(field_width)
                        .char_limit(1500),
                )
                .labelled_by(caption.id);
                crate::ui_help::form_row_end(ui, stacked);
                let caption = ui.label("API Key Header");
                changed |= ui
                    .add(
                        egui::TextEdit::singleline(&mut config.api_key_header)
                            .desired_width(field_width),
                    )
                    .labelled_by(caption.id)
                    .changed();
                crate::ui_help::form_row_end(ui, stacked);
            }
            if config.kind == ProviderKind::OpenSubtitles
                || matches!(config.auth, AuthMode::Basic | AuthMode::LoginToken)
            {
                let caption = ui.label("Username");
                ui.add(
                    egui::TextEdit::singleline(&mut secrets.username)
                        .password(true)
                        .desired_width(field_width)
                        .char_limit(500),
                )
                .labelled_by(caption.id);
                crate::ui_help::form_row_end(ui, stacked);
                let caption = ui.label("Password");
                ui.add(
                    egui::TextEdit::singleline(&mut secrets.password)
                        .password(true)
                        .desired_width(field_width)
                        .char_limit(1000),
                )
                .labelled_by(caption.id);
                crate::ui_help::form_row_end(ui, stacked);
            }
            if config.auth == AuthMode::Bearer || config.kind == ProviderKind::GenericJson {
                let caption = ui.label("Bearer Token");
                ui.add(
                    egui::TextEdit::singleline(&mut secrets.bearer_token)
                        .password(true)
                        .desired_width(field_width)
                        .char_limit(1800),
                )
                .labelled_by(caption.id);
                crate::ui_help::form_row_end(ui, stacked);
            }
            if config.auth == AuthMode::LoginToken || config.kind == ProviderKind::OpenSubtitles {
                let caption = ui.label("Login Endpoint");
                changed |= ui
                    .add(
                        egui::TextEdit::singleline(&mut config.login_endpoint)
                            .desired_width(field_width),
                    )
                    .labelled_by(caption.id)
                    .changed();
                crate::ui_help::form_row_end(ui, stacked);
            }
        },
    );
    changed
}

fn auth_label(mode: AuthMode) -> &'static str {
    match mode {
        AuthMode::None => "No Authentication",
        AuthMode::ApiKey => "API Key Header",
        AuthMode::Bearer => "Bearer Token",
        AuthMode::Basic => "HTTPS Account Login",
        AuthMode::LoginToken => "Account Login to Token",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn editor() -> ProviderSettingsUi {
        let mut store = ProviderStore::default();
        store.configs = vec![ProviderConfig::generic(), ProviderConfig::default()];
        let mut ui = ProviderSettingsUi {
            store,
            selected: 0,
            draft: None,
            new_provider: false,
            secrets: ProviderSecrets::default(),
            mapping_json: String::new(),
            host_text: String::new(),
            status: String::new(),
            error: false,
            pending: None,
            delete_confirmation: false,
            dirty: false,
            close_confirmation: false,
        };
        ui.load_selection();
        ui
    }
    #[test]
    fn credential_fields_can_be_reached_by_tab_without_a_pointer() {
        let context = egui::Context::default();
        let mut config = ProviderConfig::generic();
        config.auth = AuthMode::Basic;
        let mut secrets = ProviderSecrets::default();
        let mut focused = std::collections::HashSet::new();
        for frame in 0..12 {
            let events = if frame == 0 {
                vec![]
            } else {
                vec![egui::Event::Key {
                    key: egui::Key::Tab,
                    physical_key: None,
                    pressed: frame % 2 == 1,
                    repeat: false,
                    modifiers: Default::default(),
                }]
            };
            let _ = context.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(1200.0, 900.0),
                    )),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        credential_fields(ui, &mut config, &mut secrets);
                    });
                },
            );
            if let Some(id) = context.memory(|memory| memory.focused()) {
                focused.insert(id);
            }
        }
        assert_eq!(
            focused.len(),
            5,
            "All four masked inputs and the header input must be reachable"
        );
        assert!(secrets.is_empty());
    }
    #[test]
    fn masked_credentials_have_distinct_accessible_captions_without_exposing_values() {
        for zoom in [1.0, 2.0] {
            let context = egui::Context::default();
            context.enable_accesskit();
            context.set_zoom_factor(zoom);
            let mut config = ProviderConfig::generic();
            config.auth = AuthMode::Basic;
            let mut secrets = ProviderSecrets::default();
            secrets.api_key = "GENERATED_SECRET_ONLY".into();
            secrets.username = "GENERATED_USER_ONLY".into();
            secrets.password = "GENERATED_PASSWORD_ONLY".into();
            secrets.bearer_token = "GENERATED_TOKEN_ONLY".into();
            let output = context.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(1200.0, 900.0),
                    )),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        credential_fields(ui, &mut config, &mut secrets);
                    });
                },
            );
            let update = output.platform_output.accesskit_update.unwrap();
            let fields: Vec<_> = update
                .nodes
                .iter()
                .filter(|(_, node)| node.role() == egui::accesskit::Role::PasswordInput)
                .collect();
            assert_eq!(fields.len(), 4);
            let mut captions = std::collections::HashSet::new();
            for (_, node) in fields {
                assert_eq!(node.labelled_by().len(), 1);
                let id = node.labelled_by()[0];
                assert!(captions.insert(id));
                assert!(update.nodes.iter().any(|(other, _)| *other == id));
                assert!(node.supports_action(egui::accesskit::Action::Focus));
            }
            let tree = format!("{update:?}");
            for secret in [
                "GENERATED_SECRET_ONLY",
                "GENERATED_USER_ONLY",
                "GENERATED_PASSWORD_ONLY",
                "GENERATED_TOKEN_ONLY",
            ] {
                assert!(
                    !tree.contains(secret),
                    "A masked value leaked into the accessibility tree"
                );
            }
        }
    }
    #[test]
    fn provider_drafts_do_not_change_committed_search_settings_or_switch_silently() {
        let mut ui = editor();
        let original = serde_json::to_value(&ui.store).unwrap();
        ui.draft.as_mut().unwrap().name = "Draft provider".into();
        ui.dirty = true;
        ui.host_text = "downloads.example.org".into();
        assert!(ui.select(1).is_err());
        assert_eq!(ui.selected, 0);
        assert_eq!(serde_json::to_value(&ui.store).unwrap(), original);
        assert_ne!(ui.configs()[0].name, "Draft provider");
        ui.discard_changes();
        assert!(!ui.has_unsaved_changes());
        ui.select(1).unwrap();
        assert_eq!(serde_json::to_value(&ui.store).unwrap(), original);
    }
    #[test]
    fn provider_save_is_transactional_and_invalid_mapping_never_reaches_storage() {
        let mut ui = editor();
        let original = serde_json::to_value(&ui.store).unwrap();
        ui.draft.as_mut().unwrap().name = "Valid Draft".into();
        ui.dirty = true;
        ui.mapping_json = "invalid JSON".into();
        assert!(
            ui.save_settings_using(|_| panic!("Invalid mapping must not be persisted"))
                .is_err()
        );
        assert_eq!(serde_json::to_value(&ui.store).unwrap(), original);
        assert!(ui.dirty);
        ui.mapping_json = serde_json::to_string(&GenericMapping::default()).unwrap();
        assert!(
            ui.save_settings_using(|_| Err("Generated write failure".into()))
                .is_err()
        );
        assert_eq!(serde_json::to_value(&ui.store).unwrap(), original);
        assert!(ui.dirty);
        ui.save_settings_using(|store| {
            assert_eq!(store.configs[0].name, "Valid Draft");
            Ok(())
        })
        .unwrap();
        assert!(!ui.dirty);
        assert_eq!(ui.configs()[0].name, "Valid Draft");
        assert_eq!(
            serde_json::to_value(&ui.store.configs[1]).unwrap(),
            original["configs"][1]
        );
    }
    #[test]
    fn unsaved_credentials_block_switching_and_discard_removes_only_a_new_draft() {
        let mut ui = editor();
        let original = serde_json::to_value(&ui.store).unwrap();
        ui.secrets.api_key = "generated-secret".into();
        assert!(ui.has_unsaved_changes());
        assert!(ui.select(1).is_err());
        ui.add(ProviderConfig::generic());
        assert_eq!(ui.store.configs.len(), 2);
        assert!(!ui.secrets.is_empty());
        ui.discard_changes();
        assert!(ui.secrets.is_empty());
        assert_eq!(serde_json::to_value(&ui.store).unwrap(), original);
        ui.add(ProviderConfig::generic());
        assert_eq!(ui.store.configs.len(), 3);
        assert!(ui.new_provider);
        ui.discard_changes();
        assert_eq!(ui.store.configs.len(), 2);
        assert_eq!(serde_json::to_value(&ui.store).unwrap(), original);
    }
    #[test]
    fn failed_provider_removal_keeps_the_configured_entry_and_the_storage_reason() {
        let mut ui = editor();
        let original = serde_json::to_value(&ui.store).unwrap();
        let error = ui
            .remove_using(|_, _| Err("Reload saved providers".into()))
            .unwrap_err();
        assert_eq!(error, "Reload saved providers");
        assert_eq!(serde_json::to_value(&ui.store).unwrap(), original);
        assert_eq!(ui.selected, 0);
        ui.remove_using(|store, removed| {
            assert_eq!(store.configs.len(), 1);
            assert_eq!(removed.id, original["configs"][0]["id"].as_str().unwrap());
            Ok(())
        })
        .unwrap();
        assert_eq!(ui.store.configs.len(), 1);
    }
    #[test]
    fn failed_reload_keeps_unsaved_fields_and_successful_reload_uses_saved_providers() {
        let mut ui = editor();
        ui.draft.as_mut().unwrap().name = "Generated draft".into();
        ui.secrets.api_key = "generated replacement".into();
        ui.dirty = true;
        let mut broken = ProviderStore::default();
        broken.warning = Some("Generated unreadable document".into());
        ui.reload_from(broken);
        assert!(ui.has_unsaved_changes());
        assert_eq!(ui.draft.as_ref().unwrap().name, "Generated draft");
        assert_eq!(ui.secrets.api_key, "generated replacement");
        let mut updated = ui.store.clone();
        updated.configs.remove(0);
        ui.reload_from(updated);
        assert_eq!(ui.configs().len(), 1);
        assert_eq!(ui.draft.as_ref().unwrap().id, ui.configs()[0].id);
        assert!(!ui.has_unsaved_changes());
    }
    #[test]
    fn deleting_saved_credentials_preserves_an_unsaved_replacement_on_success_and_failure() {
        let mut ui = editor();
        ui.secrets.api_key = "generated-replacement".into();
        assert!(
            ui.delete_saved_credentials_using(|_| Err("Generated vault failure".into()))
                .is_err()
        );
        assert_eq!(ui.secrets.api_key, "generated-replacement");
        assert!(ui.has_unsaved_changes());
        assert!(ui.select(1).is_err());
        ui.delete_saved_credentials_using(|_| Ok(())).unwrap();
        assert_eq!(ui.secrets.api_key, "generated-replacement");
        assert!(ui.has_unsaved_changes());
        assert!(ui.select(1).is_err());
    }
    #[test]
    fn closing_with_an_unsaved_provider_keeps_the_draft_and_close_guard_until_reviewed() {
        let mut ui = editor();
        ui.draft.as_mut().unwrap().name = "Unsaved".into();
        ui.dirty = true;
        let context = egui::Context::default();
        let _ = context.run(egui::RawInput::default(), |ctx| {
            assert_eq!(ui.close_guard(ctx, true), CloseAction::Wait);
        });
        assert!(ui.close_confirmation);
        assert!(ui.has_unsaved_changes());
        assert_eq!(ui.draft.as_ref().unwrap().name, "Unsaved");
        let _ = context.run(egui::RawInput::default(), |ctx| {
            assert_eq!(ui.close_guard(ctx, false), CloseAction::Wait);
        });
        ui.discard_changes();
        ui.close_confirmation = false;
        let _ = context.run(egui::RawInput::default(), |ctx| {
            assert_eq!(ui.close_guard(ctx, true), CloseAction::Allow);
        });
    }
}
