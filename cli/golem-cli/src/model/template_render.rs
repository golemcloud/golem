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

use crate::model::app_raw;
use indexmap::IndexMap;
use minijinja::{Environment, Error, ErrorKind, Value};
use serde::Serialize;
use std::collections::HashMap;

pub trait TemplateRender<C>
where
    C: Serialize,
    Self: Sized,
{
    fn render(&self, env: &Environment, ctx: &C) -> Result<Self, Error>;
}

impl<C: Serialize> TemplateRender<C> for String {
    fn render(&self, env: &Environment, ctx: &C) -> Result<Self, Error> {
        // A string without an expression or statement keeps its exact bytes, including
        // shell syntax such as `${#NAME}` that MiniJinja would read as a comment.
        if !self.contains("{{") && !self.contains("{%") {
            return Ok(self.clone());
        }
        let template = env.template_from_str(self)?;
        template.render(ctx).map_err(|error| {
            if error.kind() != ErrorKind::UndefinedError {
                return error;
            }

            let context = Value::from_serialize(ctx);
            let mut missing_variables = template
                .undeclared_variables(false)
                .into_iter()
                .filter(|name| {
                    context
                        .get_attr(name)
                        .is_ok_and(|value| value.is_undefined())
                })
                .collect::<Vec<_>>();
            missing_variables.sort();

            if missing_variables.is_empty() {
                error
            } else {
                Error::new(
                    ErrorKind::UndefinedError,
                    format!(
                        "{}; missing template variable(s): {}",
                        error,
                        missing_variables.join(", ")
                    ),
                )
                .with_source(error)
            }
        })
    }
}

impl<C: Serialize, T: TemplateRender<C>> TemplateRender<C> for Option<T> {
    fn render(&self, env: &Environment, ctx: &C) -> Result<Self, Error> {
        match self {
            Some(template) => Ok(Some(template.render(env, ctx)?)),
            None => Ok(None),
        }
    }
}

impl<C: Serialize, T: TemplateRender<C>> TemplateRender<C> for Vec<T> {
    fn render(&self, env: &Environment, ctx: &C) -> Result<Self, Error> {
        self.iter().map(|elem| elem.render(env, ctx)).collect()
    }
}

impl<C: Serialize, T: TemplateRender<C>> TemplateRender<C> for HashMap<String, T> {
    fn render(&self, env: &Environment, ctx: &C) -> Result<Self, Error> {
        let mut rendered = HashMap::<String, T>::with_capacity(self.len());
        for (key, template) in self {
            rendered.insert(key.clone(), template.render(env, ctx)?);
        }
        Ok(rendered)
    }
}

impl<C: Serialize, T: TemplateRender<C>> TemplateRender<C> for IndexMap<String, T> {
    fn render(&self, env: &Environment, ctx: &C) -> Result<Self, Error> {
        let mut rendered = IndexMap::<String, T>::with_capacity(self.len());
        for (key, template) in self {
            rendered.insert(key.clone(), template.render(env, ctx)?);
        }
        Ok(rendered)
    }
}

impl<C: Serialize> TemplateRender<C> for app_raw::BuildCommand {
    fn render(&self, env: &Environment, ctx: &C) -> Result<Self, Error> {
        match self {
            app_raw::BuildCommand::External(external) => {
                Ok(app_raw::BuildCommand::External(external.render(env, ctx)?))
            }
            app_raw::BuildCommand::QuickJSCrate(generate_quickjs_crate) => Ok(
                app_raw::BuildCommand::QuickJSCrate(generate_quickjs_crate.render(env, ctx)?),
            ),
            app_raw::BuildCommand::QuickJSDTS(generate_quickjs_dts) => Ok(
                app_raw::BuildCommand::QuickJSDTS(generate_quickjs_dts.render(env, ctx)?),
            ),
            app_raw::BuildCommand::InjectToPrebuiltQuickJs(inject_to_prebuilt_quickjs) => {
                Ok(app_raw::BuildCommand::InjectToPrebuiltQuickJs(
                    inject_to_prebuilt_quickjs.render(env, ctx)?,
                ))
            }
            app_raw::BuildCommand::PreinitializeJs(preinitialize_js) => Ok(
                app_raw::BuildCommand::PreinitializeJs(preinitialize_js.render(env, ctx)?),
            ),
        }
    }
}

impl<C: Serialize> TemplateRender<C> for app_raw::ComponentDependencies {
    fn render(&self, env: &Environment, ctx: &C) -> Result<Self, Error> {
        Ok(app_raw::ComponentDependencies {
            agents: self.agents.render(env, ctx)?,
            tools: self.tools.render(env, ctx)?,
        })
    }
}

impl<C: Serialize> TemplateRender<C> for app_raw::ComponentDependencyReference {
    fn render(&self, env: &Environment, ctx: &C) -> Result<Self, Error> {
        match self {
            app_raw::ComponentDependencyReference::Shortcut(shortcut) => Ok(
                app_raw::ComponentDependencyReference::Shortcut(shortcut.render(env, ctx)?),
            ),
            app_raw::ComponentDependencyReference::Structured(structured) => Ok(
                app_raw::ComponentDependencyReference::Structured(structured.render(env, ctx)?),
            ),
        }
    }
}

impl<C: Serialize> TemplateRender<C> for app_raw::ComponentDependencyReferenceStruct {
    fn render(&self, env: &Environment, ctx: &C) -> Result<Self, Error> {
        Ok(app_raw::ComponentDependencyReferenceStruct {
            component: self.component.render(env, ctx)?,
            name: self.name.render(env, ctx)?,
        })
    }
}

impl<C: Serialize> TemplateRender<C> for app_raw::ExternalCommand {
    fn render(&self, env: &Environment, ctx: &C) -> Result<Self, Error> {
        Ok(app_raw::ExternalCommand {
            command: self.command.render(env, ctx)?,
            dir: self.dir.render(env, ctx)?,
            env: self.env.render(env, ctx)?,
            rmdirs: self.rmdirs.render(env, ctx)?,
            mkdirs: self.mkdirs.render(env, ctx)?,
            sources: self.sources.render(env, ctx)?,
            targets: self.targets.render(env, ctx)?,
        })
    }
}

impl<C: Serialize> TemplateRender<C> for app_raw::GenerateQuickJSCrate {
    fn render(&self, env: &Environment, ctx: &C) -> Result<Self, Error> {
        Ok(app_raw::GenerateQuickJSCrate {
            generate_quickjs_crate: self.generate_quickjs_crate.render(env, ctx)?,
            wit: self.wit.render(env, ctx)?,
            js_modules: {
                let mut sources = self.js_modules.iter().collect::<Vec<_>>();
                sources.sort();
                let mut rendered = HashMap::with_capacity(sources.len());
                let mut rendered_from = HashMap::<String, &String>::with_capacity(sources.len());
                for (key, value) in sources {
                    let name = key.render(env, ctx)?;
                    if let Some(previous) = rendered_from.insert(name.clone(), key) {
                        return Err(Error::new(
                            ErrorKind::InvalidOperation,
                            format!(
                                "jsModules keys '{previous}' and '{key}' both render to module name '{name}'"
                            ),
                        ));
                    }
                    rendered.insert(name, value.render(env, ctx)?);
                }
                rendered
            },
            world: self.world.render(env, ctx)?,
        })
    }
}

impl<C: Serialize> TemplateRender<C> for app_raw::GenerateQuickJSDTS {
    fn render(&self, env: &Environment, ctx: &C) -> Result<Self, Error> {
        Ok(app_raw::GenerateQuickJSDTS {
            generate_quickjs_dts: self.generate_quickjs_dts.render(env, ctx)?,
            wit: self.wit.render(env, ctx)?,
            world: self.world.render(env, ctx)?,
        })
    }
}

impl<C: Serialize> TemplateRender<C> for app_raw::InjectToPrebuiltQuickJs {
    fn render(&self, env: &Environment, ctx: &C) -> Result<Self, Error> {
        Ok(app_raw::InjectToPrebuiltQuickJs {
            inject_to_prebuilt_quickjs: self.inject_to_prebuilt_quickjs.render(env, ctx)?,
            module: self.module.render(env, ctx)?,
            into: self.into.render(env, ctx)?,
        })
    }
}

impl<C: Serialize> TemplateRender<C> for app_raw::PreinitializeJs {
    fn render(&self, env: &Environment, ctx: &C) -> Result<Self, Error> {
        Ok(app_raw::PreinitializeJs {
            preinitialize_js: self.preinitialize_js.render(env, ctx)?,
            module: self.module.render(env, ctx)?,
            into: self.into.render(env, ctx)?,
        })
    }
}

impl<C: Serialize> TemplateRender<C> for serde_json::Value {
    #[allow(clippy::only_used_in_recursion)]
    fn render(&self, env: &Environment, ctx: &C) -> Result<Self, Error> {
        Ok(match self {
            value @ serde_json::Value::Null => value.clone(),
            value @ serde_json::Value::Bool(_) => value.clone(),
            value @ serde_json::Value::Number(_) => value.clone(),
            value @ serde_json::Value::String(_) => value.clone(),
            serde_json::Value::Array(elems) => {
                let mut rendered_elems = Vec::<serde_json::Value>::with_capacity(elems.len());
                for template in elems {
                    rendered_elems.push(template.render(env, ctx)?);
                }
                serde_json::Value::Array(rendered_elems)
            }
            serde_json::Value::Object(props) => {
                let mut rendered_props =
                    serde_json::Map::<String, serde_json::Value>::with_capacity(props.len());
                for (name, template) in props {
                    rendered_props.insert(name.clone(), template.render(env, ctx)?);
                }
                serde_json::Value::Object(rendered_props)
            }
        })
    }
}

impl<C: Serialize> TemplateRender<C> for serde_json::Map<String, serde_json::Value> {
    fn render(&self, env: &Environment, ctx: &C) -> Result<Self, Error> {
        let mut rendered = serde_json::Map::<String, serde_json::Value>::with_capacity(self.len());
        for (key, template) in self {
            rendered.insert(key.clone(), template.render(env, ctx)?);
        }
        Ok(rendered)
    }
}
