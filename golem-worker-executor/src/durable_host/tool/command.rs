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

use super::{EntityCallMode, SerializableToolRpcError};
use golem_service_base::model::tool_command::ResolvedToolCommand;

pub(super) fn validate_stream_attachments(
    command: &ResolvedToolCommand,
    command_path: &[String],
    has_stdin: bool,
    has_stdout: bool,
    has_stderr: bool,
    call_mode: EntityCallMode,
) -> Result<(), SerializableToolRpcError> {
    if command.stdin_required.is_none() && has_stdin
        || command.stdin_required == Some(true) && !has_stdin
    {
        return Err(SerializableToolRpcError::ProtocolError(format!(
            "tool command {} stdin declaration does not match the supplied attachment",
            command_path.join(" ")
        )));
    }
    if call_mode != EntityCallMode::FireAndForget
        && (command.stdout_required.is_none() && has_stdout
            || command.stdout_required == Some(true) && !has_stdout)
    {
        return Err(SerializableToolRpcError::ProtocolError(format!(
            "tool command {} stdout declaration does not match the supplied attachment",
            command_path.join(" ")
        )));
    }
    if call_mode != EntityCallMode::FireAndForget
        && (command.stderr_required.is_none() && has_stderr
            || command.stderr_required == Some(true) && !has_stderr)
    {
        return Err(SerializableToolRpcError::ProtocolError(format!(
            "tool command {} stderr declaration does not match the supplied attachment",
            command_path.join(" ")
        )));
    }
    Ok(())
}
