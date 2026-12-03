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

use crate::Tracing;
use crate::app::{TestContext, cmd, flag};
use golem_cli::fs;
use indoc::indoc;
use test_r::{inherit_test_dep, test, timeout};

inherit_test_dep!(Tracing);

/// The TypeScript SDK accepts this handler, because it takes one standard multimodal value. Its
/// output is a number, which an A2A handler may not return; only the host check finds that.
const HANDLER_WITH_A_NUMBER_OUTPUT: &str = indoc! {r#"
    import { z } from 'zod';
    import { defineAgent, method, s } from '@golemcloud/golem-ts-sdk';

    export const Desk = defineAgent({
      name: 'Desk',
      id: { name: z.string() },
      methods: {
        onMessage: method({ input: { message: s.multimodal() }, returns: z.number() }),
      },
      a2a: { handler: 'onMessage' },
    });

    export const DeskImpl = Desk.implement({
      init: () => ({}),
      methods: {
        onMessage({ message }) {
          return message.length;
        },
      },
    });
"#};

#[test]
#[timeout("10 minutes")]
async fn deploy_rejects_an_a2a_handler_whose_output_breaks_the_handler_contract(
    _tracing: &Tracing,
) {
    let mut ctx = TestContext::new();
    ctx.start_server().await;
    assert!(
        ctx.cli([flag::YES, cmd::NEW, "a2a-desk", flag::TEMPLATE, "ts"])
            .await
            .success_or_dump()
    );
    ctx.cd("a2a-desk");
    fs::write_str(
        ctx.cwd_path_join("src/counter-agent.ts"),
        HANDLER_WITH_A_NUMBER_OUTPUT,
    )
    .unwrap();

    let deploy = ctx.cli([cmd::DEPLOY, flag::YES]).await;

    assert!(!deploy.success(), "the deploy must fail");
    let expected = "A2A handler `onMessage` is not valid: its output is";
    assert!(
        deploy.stdout_contains(expected) || deploy.stderr_contains(expected),
        "the deploy must name the broken handler contract"
    );
    let components = ctx.cli([cmd::COMPONENT, cmd::LIST]).await;
    assert!(
        !components.stdout_contains("a2a-desk:ts-main"),
        "the deploy must not upload the component"
    );
}
