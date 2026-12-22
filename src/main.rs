//! `oms-tool-edit` — Out-of-process confined Protobuf RPC tool binary hosting the hashline `edit` tool.

#![forbid(unsafe_code)]

use oms_contracts::ConnectionEpoch;
use oms_tool_edit::build_rpc_server;
use std::env;
use std::process::ExitCode;
use std::time::Duration;

fn parse_epoch(raw: &str) -> Result<ConnectionEpoch, String> {
    let val: u64 = raw
        .parse()
        .map_err(|e| format!("invalid --connection-epoch `{raw}`: {e}"))?;
    if val == 0 {
        return Err("--connection-epoch must be >= 1".to_owned());
    }
    Ok(ConnectionEpoch::new(val))
}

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
            epoch = Some(parse_epoch(&val)?);
        } else if let Some(val) = arg.strip_prefix("--connection-epoch=") {
            epoch = Some(parse_epoch(val)?);
        } else {
            return Err(format!("unknown argument `{arg}`"));
        }
    }
    Ok(epoch.unwrap_or_else(ConnectionEpoch::initial))
}

fn main() -> ExitCode {
    let connection_epoch = match parse_args(env::args()) {
        Ok(ep) => ep,
        Err(msg) => {
            eprintln!("oms-tool-edit: {msg}");
            return ExitCode::from(2);
        }
    };

    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            eprintln!("oms-tool-edit: failed to build Tokio current_thread runtime: {err}");
            return ExitCode::FAILURE;
        }
    };

    let result = rt.block_on(build_rpc_server().serve_stdio(connection_epoch));
    rt.shutdown_timeout(Duration::from_millis(250));

    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("oms-tool-edit: RPC server exited with error: {err}");
            ExitCode::FAILURE
        }
    }
}
