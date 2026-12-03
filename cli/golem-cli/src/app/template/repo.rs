// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Golem Source License v1.1 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://license.golem.cloud/LICENSE
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use crate::app::template::AppTemplateName;
use crate::app::template::metadata::AppTemplateMetadata;
use crate::app::template::template::{
    AppTemplate, AppTemplateAgent, AppTemplateCommon, AppTemplateCommonOnDemand,
    AppTemplateComponent, AppTemplatesForLanguage,
};
use crate::fs;
use crate::model::app_raw;
use crate::model::language::GuestLanguage;
use anyhow::{Context, anyhow, bail};
use include_dir::{Dir, include_dir};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

pub static TEMPLATES_DIR: Dir<'static> = include_dir!("$OUT_DIR/templates");

pub type GroupedAppTemplates = BTreeMap<GuestLanguage, AppTemplatesForLanguage>;

static TEMPLATE_REPO: LazyLock<anyhow::Result<AppTemplateRepo>> =
    LazyLock::new(|| AppTemplateRepo::new(false));
static TEMPLATES_REPO_DEV_MODE: LazyLock<anyhow::Result<AppTemplateRepo>> =
    LazyLock::new(|| AppTemplateRepo::new(true));

/// A component template defined by a built-in, on-demand loaded common template.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuiltinComponentTemplate {
    pub language: GuestLanguage,
    /// The component templates this template inherits from.
    pub templates: Vec<String>,
}

#[derive(Debug)]
pub struct AppTemplateRepo {
    dev_mode: bool,
    languages: HashSet<GuestLanguage>,
    templates: GroupedAppTemplates,
    builtin_component_templates: BTreeMap<String, BuiltinComponentTemplate>,
}

impl AppTemplateRepo {
    fn new(dev_mode: bool) -> anyhow::Result<Self> {
        let templates = Self::collect_grouped_templates(dev_mode)?;
        let builtin_component_templates = Self::collect_builtin_component_templates(&templates)?;
        Ok(Self {
            dev_mode,
            languages: templates.keys().cloned().collect::<HashSet<_>>(),
            templates,
            builtin_component_templates,
        })
    }

    pub fn builtin_component_templates(&self) -> &BTreeMap<String, BuiltinComponentTemplate> {
        &self.builtin_component_templates
    }

    /// Languages whose built-in component templates are needed by the referenced template
    /// names, including the templates inherited by the referenced built-in templates.
    pub fn builtin_template_languages<'a>(
        &self,
        referenced_template_names: impl IntoIterator<Item = &'a String>,
    ) -> BTreeSet<GuestLanguage> {
        builtin_template_languages(&self.builtin_component_templates, referenced_template_names)
    }

    /// Fails with a hint to pass `--dev-mode` when one of the referenced template names is a
    /// built-in template that exists only in dev mode and the manifests do not declare it.
    pub fn ensure_builtin_templates_available<'a>(
        &self,
        referenced_template_names: impl IntoIterator<Item = &'a String>,
        declared_template_names: &BTreeSet<String>,
    ) -> anyhow::Result<()> {
        if self.dev_mode {
            return Ok(());
        }
        for name in referenced_template_names {
            if !self.builtin_component_templates.contains_key(name)
                && !declared_template_names.contains(name)
                && Self::get(true)?
                    .builtin_component_templates
                    .contains_key(name)
            {
                bail!(
                    "The built-in template `{name}` is available only in dev mode; pass the global --dev-mode flag"
                );
            }
        }
        Ok(())
    }

    pub fn get(dev_mode: bool) -> anyhow::Result<&'static AppTemplateRepo> {
        if dev_mode {
            TEMPLATES_REPO_DEV_MODE.as_ref().map_err(|err| anyhow!(err))
        } else {
            TEMPLATE_REPO.as_ref().map_err(|err| anyhow!(err))
        }
    }

    pub fn languages(&self) -> &HashSet<GuestLanguage> {
        &self.languages
    }

    pub fn common_template(
        &self,
        language: GuestLanguage,
    ) -> anyhow::Result<&Option<AppTemplateCommon>> {
        Ok(&self.language_templates(language)?.common)
    }

    pub fn common_template_file_contents(
        &self,
        language: GuestLanguage,
        relative_path: &Path,
    ) -> anyhow::Result<Option<String>> {
        let Some(common_template) = self.common_template(language)?.as_ref() else {
            return Ok(None);
        };

        Self::template_file_contents(&common_template.0, relative_path)
    }

    pub fn common_on_demand_template(
        &self,
        language: GuestLanguage,
    ) -> anyhow::Result<&Option<AppTemplateCommonOnDemand>> {
        Ok(&self.language_templates(language)?.common_on_demand)
    }

    pub fn component_templates(
        &self,
        language: GuestLanguage,
    ) -> anyhow::Result<&Option<AppTemplateComponent>> {
        Ok(&self.language_templates(language)?.component)
    }

    pub fn component_template(
        &self,
        language: GuestLanguage,
    ) -> anyhow::Result<&Option<AppTemplateComponent>> {
        Ok(&self.language_templates(language)?.component)
    }

    pub fn agent_templates(
        &self,
        language: GuestLanguage,
    ) -> anyhow::Result<&BTreeMap<AppTemplateName, AppTemplateAgent>> {
        Ok(&self.language_templates(language)?.agent)
    }

    pub fn agent_template(
        &self,
        template_name: &AppTemplateName,
    ) -> anyhow::Result<&AppTemplateAgent> {
        self.language_templates(template_name.language())?
            .agent
            .get(template_name)
            .ok_or_else(|| {
                anyhow!(
                    "{} template '{}' not found",
                    template_name.language(),
                    template_name
                )
            })
    }

    pub fn search_agent_templates(
        &self,
        language: Option<GuestLanguage>,
        query: Option<&str>,
    ) -> BTreeMap<GuestLanguage, BTreeMap<&AppTemplateName, &AppTemplateAgent>> {
        let query = query.map(|q| q.to_lowercase());
        let query = query.as_ref();

        self.templates
            .iter()
            .filter(|&(&lang, _)| language.is_none_or(|l| lang == l))
            .map(|(lang, lang_templates)| {
                (
                    *lang,
                    lang_templates
                        .agent
                        .iter()
                        .filter(|(name, template)| {
                            query.is_none_or(|q| {
                                name.name().to_lowercase().contains(q)
                                    || template.0.description().to_lowercase().contains(q)
                            })
                        })
                        .collect(),
                )
            })
            .collect()
    }

    fn language_templates(
        &self,
        language: GuestLanguage,
    ) -> anyhow::Result<&AppTemplatesForLanguage> {
        self.templates.get(&language).ok_or_else(|| {
            let dev_only = !self.dev_mode
                && Self::get(true).is_ok_and(|dev| dev.templates.contains_key(&language));
            if dev_only {
                anyhow!(
                    "The {language} templates are available only in dev mode; pass the global --dev-mode flag"
                )
            } else {
                anyhow!("No templates are available for {}", language)
            }
        })
    }

    fn collect_grouped_templates(dev_mode: bool) -> anyhow::Result<GroupedAppTemplates> {
        let mut templates = BTreeMap::<GuestLanguage, AppTemplatesForLanguage>::new();

        for template in Self::collect_templates(dev_mode)? {
            let entry = templates.entry(template.language).or_default();
            match &template.metadata {
                AppTemplateMetadata::Common { .. } => {
                    if entry.common.is_some() {
                        bail!(
                            "Multiple common templates found for {}",
                            template.language.name()
                        );
                    }
                    entry.common = Some(AppTemplateCommon(template));
                }
                AppTemplateMetadata::CommonOnDemand { .. } => {
                    if entry.common_on_demand.is_some() {
                        bail!(
                            "Multiple common on-demand templates found for {}",
                            template.language.name()
                        );
                    }
                    entry.common_on_demand = Some(AppTemplateCommonOnDemand(template));
                }
                AppTemplateMetadata::Component { .. } => {
                    if entry.component.is_some() {
                        bail!(
                            "Multiple component templates found for {}",
                            template.language.name()
                        );
                    }
                    entry.component = Some(AppTemplateComponent(template));
                }
                AppTemplateMetadata::Agent { .. } => {
                    entry
                        .agent
                        .insert(template.name.clone(), AppTemplateAgent(template));
                }
            }
        }

        Ok(templates)
    }

    fn collect_builtin_component_templates(
        templates: &GroupedAppTemplates,
    ) -> anyhow::Result<BTreeMap<String, BuiltinComponentTemplate>> {
        let mut builtin_templates = BTreeMap::new();
        for (language, language_templates) in templates {
            let Some(common_on_demand) = &language_templates.common_on_demand else {
                continue;
            };
            let Some(source) =
                Self::template_file_contents(&common_on_demand.0, Path::new("golem.yaml"))?
            else {
                continue;
            };
            let application = app_raw::Application::from_yaml_str(&source).map_err(|err| {
                anyhow!(
                    "Failed to parse the built-in {} component templates: {err}",
                    language.name()
                )
            })?;
            for (name, template) in application.component_templates {
                if template.guest_language != Some(*language) {
                    bail!(
                        "Built-in component template {name} must declare guestLanguage: {}",
                        language.id()
                    );
                }
                let builtin_template = BuiltinComponentTemplate {
                    language: *language,
                    templates: template.templates.into_vec(),
                };
                if builtin_templates
                    .insert(name.clone(), builtin_template)
                    .is_some()
                {
                    bail!("Built-in component template {name} is defined multiple times");
                }
            }
        }
        Ok(builtin_templates)
    }

    pub fn common_template_skill_files(
        &self,
        language: GuestLanguage,
    ) -> anyhow::Result<Vec<(PathBuf, String)>> {
        let Some(common_template) = self.common_template(language)?.as_ref() else {
            return Ok(Vec::new());
        };

        let skills_path = common_template.0.template_path.join(".agents/skills");
        let Some(skills_dir) = TEMPLATES_DIR.get_dir(&skills_path) else {
            return Ok(Vec::new());
        };

        let mut result = Vec::new();
        Self::collect_skill_files(skills_dir, &common_template.0.template_path, &mut result)?;
        Ok(result)
    }

    fn collect_skill_files(
        dir: &Dir,
        template_root: &Path,
        result: &mut Vec<(PathBuf, String)>,
    ) -> anyhow::Result<()> {
        for entry in dir.entries() {
            if let Some(sub_dir) = entry.as_dir() {
                Self::collect_skill_files(sub_dir, template_root, result)?;
            } else if let Some(file) = entry.as_file()
                && fs::file_name_to_str(file.path())? == "SKILL.md"
            {
                let relative_path = fs::strip_prefix_or_err(file.path(), template_root)?;
                let contents = file
                    .contents_utf8()
                    .ok_or_else(|| {
                        anyhow!("Skill file is not valid UTF-8: {}", file.path().display())
                    })?
                    .to_string();
                result.push((relative_path.to_path_buf(), contents));
            }
        }
        Ok(())
    }

    fn template_file_contents(
        template: &AppTemplate,
        relative_path: &Path,
    ) -> anyhow::Result<Option<String>> {
        let file_path = template.template_path.join(relative_path);
        let Some(file) = TEMPLATES_DIR.get_file(file_path.as_path()) else {
            return Ok(None);
        };

        let source = file
            .contents_utf8()
            .ok_or_else(|| anyhow!("Template file is not valid UTF-8: {}", file_path.display()))?;

        Ok(Some(source.to_string()))
    }

    fn collect_templates(dev_mode: bool) -> anyhow::Result<Vec<AppTemplate>> {
        let mut result = vec![];
        for entry in TEMPLATES_DIR.entries() {
            let Some(lang_dir) = entry.as_dir() else {
                continue;
            };

            let lang_dir_name = fs::file_name_to_str(lang_dir.path())?;

            let Some(lang) = GuestLanguage::from_id_string(lang_dir_name) else {
                bail!(
                    "Invalid guest language template directory: {}",
                    lang_dir.path().display()
                );
            };

            for sub_entry in lang_dir.entries() {
                if let Some(template_dir) = sub_entry.as_dir() {
                    let mut template = AppTemplate::load(lang, template_dir.path())?;
                    if template.metadata.is_common_on_demand() {
                        template.content_hash = Some(Self::hash_template_dir(template_dir)?);
                    }
                    if dev_mode || !template.dev_only() {
                        result.push(template);
                    }
                }
            }
        }
        Ok(result)
    }

    fn hash_template_dir(template_dir: &Dir) -> anyhow::Result<String> {
        let mut file_hashes_by_path = BTreeMap::<String, String>::new();
        let root = template_dir.path();
        Self::collect_file_hashes(template_dir, root, &mut file_hashes_by_path)?;
        let serialized = serde_json::to_vec(&file_hashes_by_path)
            .context("Failed to serialize on-demand template file hash map")?;
        Ok(blake3::hash(&serialized).to_hex().to_string())
    }

    fn collect_file_hashes(
        dir: &Dir,
        root: &Path,
        file_hashes: &mut BTreeMap<String, String>,
    ) -> anyhow::Result<()> {
        for entry in dir.entries() {
            if let Some(sub_dir) = entry.as_dir() {
                Self::collect_file_hashes(sub_dir, root, file_hashes)?;
            } else if let Some(file) = entry.as_file() {
                let relative_path = fs::strip_prefix_or_err(file.path(), root)?;
                let mut relative_path_str = fs::path_to_str(relative_path)?.to_string();
                if std::path::MAIN_SEPARATOR != '/' {
                    relative_path_str = relative_path_str.replace('\\', "/");
                }
                let hash = blake3::hash(file.contents()).to_hex().to_string();
                file_hashes.insert(relative_path_str, hash);
            }
        }
        Ok(())
    }
}

fn builtin_template_languages<'a>(
    builtin_templates: &BTreeMap<String, BuiltinComponentTemplate>,
    referenced_template_names: impl IntoIterator<Item = &'a String>,
) -> BTreeSet<GuestLanguage> {
    let mut languages = BTreeSet::new();
    let mut visited = HashSet::new();
    let mut pending = referenced_template_names
        .into_iter()
        .map(String::as_str)
        .collect::<Vec<_>>();
    while let Some(name) = pending.pop() {
        if !visited.insert(name) {
            continue;
        }
        if let Some(template) = builtin_templates.get(name) {
            languages.insert(template.language);
            pending.extend(template.templates.iter().map(String::as_str));
        }
    }
    languages
}

#[cfg(test)]
mod tests {
    use super::{
        AppTemplateRepo, BuiltinComponentTemplate, TEMPLATES_DIR, builtin_template_languages,
    };
    use crate::model::app_raw::{Application, BuildCommand};
    use crate::model::language::GuestLanguage;
    use std::collections::{BTreeMap, BTreeSet};
    use std::fs as stdfs;
    use std::path::{Path, PathBuf};
    use test_r::test;

    #[test]
    fn public_agent_templates_share_the_core_examples() {
        let repo = AppTemplateRepo::get(false).unwrap();
        for language in repo.languages() {
            let actual = repo
                .agent_templates(*language)
                .unwrap()
                .keys()
                .map(|name| name.name())
                .collect::<BTreeSet<_>>();
            let mut expected =
                BTreeSet::from(["default", "human-in-the-loop", "json", "streaming"]);
            // Go snapshot recovery is not supported.
            if *language != GuestLanguage::Go {
                expected.insert("snapshotting");
            }
            if *language == GuestLanguage::TypeScript {
                expected.extend(["counter-arktype", "counter-valibot"]);
            }
            assert_eq!(actual, expected, "template set for {language}");
        }
    }

    #[test]
    fn builtin_component_templates_declare_their_languages() {
        let repo = AppTemplateRepo::get(false).unwrap();
        let languages = repo
            .builtin_component_templates()
            .iter()
            .map(|(name, template)| (name.as_str(), template.language))
            .collect::<BTreeMap<_, _>>();

        assert_eq!(
            languages,
            BTreeMap::from([
                ("go", GuestLanguage::Go),
                ("effect", GuestLanguage::Effect),
                ("moonbit", GuestLanguage::MoonBit),
                ("rust", GuestLanguage::Rust),
                ("scala", GuestLanguage::Scala),
                ("ts", GuestLanguage::TypeScript),
            ])
        );
    }

    #[test]
    fn python_templates_exist_only_in_dev_mode() {
        let public = AppTemplateRepo::get(false).unwrap();
        assert!(!public.languages().contains(&GuestLanguage::Python));
        assert!(!public.builtin_component_templates().contains_key("python"));
        let python = String::from("python");
        let rust = String::from("rust");
        let none = BTreeSet::new();
        for error in [
            public.common_template(GuestLanguage::Python).unwrap_err(),
            public
                .ensure_builtin_templates_available([&rust, &python], &none)
                .unwrap_err(),
        ] {
            assert!(error.to_string().contains("--dev-mode"), "{error}");
        }
        public
            .ensure_builtin_templates_available([&rust, &String::from("my-template")], &none)
            .unwrap();
        // Outside dev mode, `python` is not reserved, so an application may declare its own.
        let declared = BTreeSet::from([python.clone()]);
        public
            .ensure_builtin_templates_available([&rust, &python], &declared)
            .unwrap();

        let dev = AppTemplateRepo::get(true).unwrap();
        dev.ensure_builtin_templates_available([&python], &none)
            .unwrap();
        // The Python SDK supports only primitive synchronous methods so far.
        assert_eq!(
            dev.agent_templates(GuestLanguage::Python)
                .unwrap()
                .keys()
                .map(|name| name.name())
                .collect::<BTreeSet<_>>(),
            BTreeSet::from(["default"])
        );
        assert!(
            dev.common_template(GuestLanguage::Python)
                .unwrap()
                .is_some()
        );
        assert!(
            dev.component_templates(GuestLanguage::Python)
                .unwrap()
                .is_some()
        );
        assert_eq!(
            dev.builtin_component_templates()
                .get("python")
                .map(|template| template.language),
            Some(GuestLanguage::Python)
        );
    }

    #[test]
    fn builtin_template_languages_follow_only_builtin_template_names() {
        let repo = AppTemplateRepo::get(false).unwrap();
        let referenced = ["ts", "rust-helpers", "custom-ts", "moonbit-local"].map(String::from);

        assert_eq!(
            repo.builtin_template_languages(&referenced),
            BTreeSet::from([GuestLanguage::TypeScript])
        );
    }

    #[test]
    fn builtin_template_languages_include_inherited_builtin_templates() {
        let builtin = |language, templates: &[&str]| BuiltinComponentTemplate {
            language,
            templates: templates.iter().map(|name| name.to_string()).collect(),
        };
        let builtin_templates = BTreeMap::from([
            ("ts".to_string(), builtin(GuestLanguage::TypeScript, &[])),
            (
                "ts-wrapper".to_string(),
                builtin(GuestLanguage::TypeScript, &["rust-helper"]),
            ),
            (
                "rust-helper".to_string(),
                builtin(GuestLanguage::Rust, &["ts-wrapper"]),
            ),
            ("scala".to_string(), builtin(GuestLanguage::Scala, &[])),
        ]);

        assert_eq!(
            builtin_template_languages(&builtin_templates, &["ts-wrapper".to_string()]),
            BTreeSet::from([GuestLanguage::TypeScript, GuestLanguage::Rust])
        );
        assert_eq!(
            builtin_template_languages(&builtin_templates, &["unknown".to_string()]),
            BTreeSet::new()
        );
    }

    fn canonical_skill_path() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../golem-skills/skills/common/golem-new-project/SKILL.md")
    }

    #[test]
    fn embedded_common_bootstrap_skill_matches_canonical_source() {
        let repo = AppTemplateRepo::get(false).unwrap();
        let canonical = stdfs::read_to_string(canonical_skill_path()).unwrap();

        let relative_path = Path::new(".agents/skills/golem-new-project/SKILL.md");

        for language in [
            GuestLanguage::TypeScript,
            GuestLanguage::Effect,
            GuestLanguage::Rust,
            GuestLanguage::Scala,
        ] {
            let embedded = repo
                .common_template_file_contents(language, relative_path)
                .unwrap()
                .unwrap();

            assert_eq!(
                embedded,
                canonical,
                "{} common template skill drifted for {}",
                language.name(),
                relative_path.display(),
            );
        }
    }

    #[test]
    fn moonbit_embed_commands_use_the_component_build_root() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("common");
        AppTemplateRepo::get(false)
            .unwrap()
            .common_on_demand_template(GuestLanguage::MoonBit)
            .unwrap()
            .as_ref()
            .unwrap()
            .generate(
                &golem_common::model::application::ApplicationName("demo".into()),
                dir.path(),
                &target,
            )
            .unwrap();
        let template_source = std::fs::read_to_string(target.join("golem.yaml")).unwrap();
        let application = Application::from_yaml_str(&template_source).unwrap();

        let expected_commands = [
            ("moonbit", "debug", "wasm", "debug", "agent-guest"),
            ("moonbit", "release", "wasm", "release", "agent-guest"),
            ("moonbit", "debug-gc", "wasm-gc", "debug", "agent-guest"),
            ("moonbit", "release-gc", "wasm-gc", "release", "agent-guest"),
        ];

        let embed_command_count = application
            .component_templates
            .values()
            .flat_map(|template| template.presets.values())
            .flat_map(|preset| &preset.build)
            .filter(|command| {
                matches!(
                    command,
                    BuildCommand::External(command)
                        if command.command.starts_with("wasm-tools component embed ")
                )
            })
            .count();
        assert_eq!(embed_command_count, expected_commands.len());

        for (template_name, preset_name, backend, profile, world) in expected_commands {
            let preset = &application.component_templates[template_name].presets[preset_name];
            let embed_commands = preset
                .build
                .iter()
                .filter_map(|command| match command {
                    BuildCommand::External(command)
                        if command.command.starts_with("wasm-tools component embed ") =>
                    {
                        Some(command)
                    }
                    _ => None,
                })
                .collect::<Vec<_>>();

            assert_eq!(embed_commands.len(), 1, "{template_name}.{preset_name}");
            let embed_command = embed_commands[0];
            assert!(
                embed_command.command.contains(&format!("--world {world} ")),
                "{template_name}.{preset_name} does not embed world {world}"
            );
            assert_eq!(
                embed_command.dir.as_deref(),
                Some("{{ componentBuildRootDir }}"),
                "{template_name}.{preset_name}"
            );
            let core_wasm = embed_command
                .sources
                .iter()
                .find(|source| source.contains("_build"))
                .unwrap();
            for package in [
                "demo.wasm",
                "counter/counter.wasm",
                "nested/counter/counter.wasm",
            ] {
                let rendered = minijinja::Environment::new()
                    .render_str(
                        core_wasm,
                        minijinja::context! {
                            componentBuildRootDir => "/app",
                            componentName => "another-namespace:counter",
                            moonbitBuildPackagePath => package,
                        },
                    )
                    .unwrap();
                assert_eq!(
                    rendered,
                    format!("/app/_build/{backend}/{profile}/build/demo/{package}")
                );
            }
            let rendered = minijinja::Environment::new()
                .render_str(
                    core_wasm,
                    minijinja::context! {
                        appRootDir => "/consumer",
                        componentBuildRootDir => "/producer",
                        moonbitProducerName => "source-app",
                        moonbitBuildPackagePath => "source-app.wasm",
                    },
                )
                .unwrap();
            assert_eq!(
                rendered,
                format!("/producer/_build/{backend}/{profile}/build/source-app/source-app.wasm")
            );
        }
    }

    /// Every `wasm-tools` step must declare both `sources` and `targets`, otherwise
    /// it re-runs on every build and keeps re-touching the component wasm, which in
    /// turn re-triggers the output copy and `gen-bridge`. Declaring only one of the
    /// two silently degrades to the same always-run behaviour, so assert on both.
    #[test]
    fn moonbit_wasm_tools_commands_declare_sources_and_targets() {
        let template_source = TEMPLATES_DIR
            .get_file("moonbit/common-on-demand/golem.yaml")
            .unwrap()
            .contents_utf8()
            .unwrap();
        let application = Application::from_yaml_str(template_source).unwrap();

        let mut checked = 0;
        for (template_name, template) in &application.component_templates {
            for (preset_name, preset) in &template.presets {
                for command in &preset.build {
                    let BuildCommand::External(command) = command else {
                        continue;
                    };
                    if !command.command.starts_with("wasm-tools component ") {
                        continue;
                    }
                    assert!(
                        !command.sources.is_empty(),
                        "{template_name}.{preset_name}: `{}` declares no sources",
                        command.command
                    );
                    assert!(
                        !command.targets.is_empty(),
                        "{template_name}.{preset_name}: `{}` declares no targets",
                        command.command
                    );
                    assert_eq!(
                        command.targets.len(),
                        1,
                        "{template_name}.{preset_name}: `{}` must declare exactly one target, \
                         because the up-to-date check takes the newest of them",
                        command.command
                    );
                    checked += 1;
                }
            }
        }

        // 1 component template x 4 presets (wasm and wasm-gc, debug and release) x (embed + new)
        assert_eq!(checked, 8);
    }
}
