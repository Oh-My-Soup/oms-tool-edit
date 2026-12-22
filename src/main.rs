//! `oms-tool-edit` — Out-of-process confined Protobuf RPC tool binary hosting the hashline `edit` tool.

#![forbid(unsafe_code)]
#![expect(
    clippy::print_stderr,
    reason = "startup and exit diagnostics go to stderr; stdout carries only RPC frames"
)]

use std::{env, process::ExitCode};

use oms_contracts::ConnectionEpoch;
use oms_sdk::{parse_connection_epoch, run_stdio_server};
use oms_tool_edit::build_rpc_server;

fn parse_args<I>(args: I) -> Result<ConnectionEpoch, String>
where
    I: IntoIterator<Item = String>,
{
    let mut iter = args.into_iter().skip(1);
    let mut epoch: Option<ConnectionEpoch> = None;
    while let Some(arg) = iter.next() {
        if arg == "--connection-epoch" {
            let val = iter
                .next()
                .ok_or_else(|| "missing value for --connection-epoch".to_owned())?;
            epoch = Some(parse_connection_epoch(&val)?);
        } else if let Some(val) = arg.strip_prefix("--connection-epoch=") {
            epoch = Some(parse_connection_epoch(val)?);
        } else {
            return Err(format!("unknown argument `{arg}`"));
        }
    }
    Ok(epoch.unwrap_or_else(ConnectionEpoch::initial))
}

fn main() -> ExitCode {
    let connection_epoch = match parse_args(env::args()) {
        Ok(epoch) => epoch,
        Err(msg) => {
            eprintln!("oms-tool-edit: {msg}");
            return ExitCode::from(2);
        }
    };

    run_stdio_server(
        "oms-tool-edit",
        build_rpc_server().serve_stdio(connection_epoch),
    )
}
