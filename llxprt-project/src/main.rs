use llxprt_project::{Catalog, Error, Request, Result};
use std::{
    io::{self, Read},
    process::ExitCode,
};
fn run() -> Result<serde_json::Value> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    if args != ["request", "--json"] {
        return Err(Error::Invalid);
    }
    let mut input = Vec::new();
    io::stdin().take(65537).read_to_end(&mut input)?;
    let request = Request::parse(&input)?;
    if let Some(_path) = std::env::var_os("LLXPRT_PROJECT_TEST_ROOT") {
        #[cfg(any(debug_assertions, feature = "fixtures"))]
        return Catalog::fixture_cli(_path.into())?.execute(request);
        #[cfg(not(any(debug_assertions, feature = "fixtures")))]
        return Err(Error::Invalid);
    }
    Catalog::local()?.execute(request)
}
fn main() -> ExitCode {
    let (code, value) = match run() {
        Ok(v) => (0, v),
        Err(e) => e.response(),
    };
    println!("{value}");
    ExitCode::from(code)
}
