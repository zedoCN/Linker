use std::ffi::OsStr;
use std::net::Ipv4Addr;

use axum::{Router, response::Html, routing::get};
use tokio::net::TcpListener;

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args_os().skip(1);
    let option = args.next();
    let open_browser = match (option.as_deref(), args.next()) {
        (None, None) => true,
        (Some(option), None) if option == OsStr::new("--no-open") => false,
        (Some(option), None) if option == OsStr::new("--help") => {
            println!("用法\n  linker [--no-open]\n\n--no-open  仅在终端显示本地界面地址");
            return Ok(());
        }
        _ => return Err("用法：linker [--no-open]".into()),
    };

    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let url = format!("http://{}/", listener.local_addr()?);
    let app = Router::new().route("/", get(|| async { Html(include_str!("index.html")) }));

    println!("{url}");
    if open_browser && let Err(error) = open::that_detached(&url) {
        eprintln!("无法自动打开浏览器，请手动访问上面的地址。{error}");
    }

    axum::serve(listener, app).await?;
    Ok(())
}
