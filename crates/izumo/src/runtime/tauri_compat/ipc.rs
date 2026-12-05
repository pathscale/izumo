use crate::{ApplicationDocument, ipc::ipc_allowed};
use http::{Method, Request};
use tauri_runtime::webview::{DetachedWebview, WebviewIpcHandler};
use tauri_runtime::{Runtime, UserEvent};

fn ipc_request(page_url: &str, body: String) -> Result<Request<String>, http::Error> {
    Request::builder()
        .method(Method::POST)
        .uri(page_url)
        .body(body)
}

/// Connect the document's `window.ipc.postMessage` host hook to Tauri's existing IPC handler.
///
/// JavaScript invokes the handler on the document's owning thread. Tauri may finish a command
/// asynchronously; its response returns through the webview dispatcher's `eval_script` queue.
pub fn attach_ipc_handler<T, R>(
    document: &mut ApplicationDocument,
    page_url: String,
    webview: DetachedWebview<T, R>,
    handler: WebviewIpcHandler<T, R>,
) -> tauri_runtime::Result<()>
where
    T: UserEvent,
    R: Runtime<T>,
{
    let requested_url = url::Url::parse(&page_url)
        .map_err(|error| tauri_runtime::Error::CreateWebview(Box::new(error)))?;
    let page_url = document
        .host
        .current_url(document.document.as_ref())
        .unwrap_or_else(|| requested_url.clone());
    let urls = [requested_url, page_url.clone()];
    document.host.set_ipc_handler(
        document.document.as_mut(),
        Box::new(move |body| {
            if !ipc_allowed(&urls) {
                return;
            }
            match ipc_request(page_url.as_str(), body) {
                Ok(request) => handler(webview.clone(), request),
                Err(error) => eprintln!("izumo: could not construct IPC request: {error}"),
            }
        }),
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ipc_request_preserves_body_and_page_url() {
        let request = ipc_request("tauri://localhost/settings", r#"{"cmd":"greet"}"#.into())
            .expect("valid request");
        assert_eq!(request.method(), Method::POST);
        assert_eq!(request.uri(), "tauri://localhost/settings");
        assert_eq!(request.body(), r#"{"cmd":"greet"}"#);
    }
}
