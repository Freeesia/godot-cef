//! HTTP(S) request interception for registered hosts.
//!
//! The schemes listed in `godot_cef/advanced/intercepted_schemes` are intercepted the
//! same way. Requests whose host is registered with `CefRequestInterceptor.set_hosts` never
//! reach the network: they are queued for Godot, which drains them with
//! `take_requests` and answers each with `respond`. Requests to other hosts use
//! the built-in handlers. The handler factories are registered on the shared
//! request context, so interception applies to every browser and frame.

use cef::{
    CefStringMultimap, CefStringUtf16, ImplPostData, ImplPostDataElement, ImplRequest,
    ImplResourceHandler, ImplResponse, ImplSchemeHandlerFactory, ResourceHandler,
    SchemeHandlerFactory, WrapResourceHandler, WrapSchemeHandlerFactory, rc::Rc,
    wrap_resource_handler, wrap_scheme_handler_factory,
};
use godot::builtin::{PackedByteArray, PackedStringArray, VarArray, VarDictionary};
use godot::prelude::*;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, LazyLock, Mutex, RwLock};
use url::Url;

struct InterceptedRequest {
    id: i64,
    url: String,
    method: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

#[derive(Default)]
struct Response {
    status: i32,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

/// CEF documents `CefCallback::Continue` as callable from any thread.
struct SendCallback(cef::Callback);
unsafe impl Send for SendCallback {}

#[derive(Default)]
struct Exchange {
    response: Option<Response>,
    offset: usize,
}

#[derive(Default)]
struct Registry {
    next_id: i64,
    requests: VecDeque<InterceptedRequest>,
    waiting: HashMap<i64, (Arc<Mutex<Exchange>>, SendCallback)>,
}

static HOSTS: LazyLock<RwLock<HashSet<String>>> = LazyLock::new(Default::default);
static REGISTRY: LazyLock<Mutex<Registry>> = LazyLock::new(Default::default);

fn is_intercepted(url: &str) -> bool {
    let Ok(url) = Url::parse(url) else {
        return false;
    };
    let Some(host) = url.host_str() else {
        return false;
    };
    HOSTS
        .read()
        .map(|hosts| hosts.contains(&host.to_ascii_lowercase()))
        .unwrap_or(false)
}

fn read_body(request: &cef::Request) -> Vec<u8> {
    let mut body = Vec::new();
    let Some(post_data) = request.post_data() else {
        return body;
    };
    // The binding fills as many elements as the vector already holds.
    let mut elements: Vec<Option<cef::PostDataElement>> =
        (0..post_data.element_count()).map(|_| None).collect();
    post_data.elements(Some(&mut elements));
    for element in elements.into_iter().flatten() {
        let count = element.bytes_count();
        if count == 0 {
            continue;
        }
        let start = body.len();
        body.resize(start + count, 0);
        let read = element.bytes(count, body[start..].as_mut_ptr());
        body.truncate(start + read);
    }
    body
}

fn read_headers(request: &cef::Request) -> Vec<(String, String)> {
    let mut map = CefStringMultimap::new();
    request.header_map(Some(&mut map));
    map.into_iter()
        .flat_map(|(name, values)| values.into_iter().map(move |value| (name.clone(), value)))
        .collect()
}

#[derive(Clone, Default)]
pub struct InterceptHandler {
    id: Arc<Mutex<Option<i64>>>,
    exchange: Arc<Mutex<Exchange>>,
}

wrap_resource_handler! {
    pub struct InterceptResourceHandler {
        handler: InterceptHandler,
    }

    impl ResourceHandler {
        fn open(
            &self,
            request: Option<&mut cef::Request>,
            handle_request: Option<&mut ::std::os::raw::c_int>,
            callback: Option<&mut cef::Callback>,
        ) -> ::std::os::raw::c_int {
            let (Some(request), Some(callback)) = (request, callback) else {
                return false as _;
            };
            let url = CefStringUtf16::from(&request.url()).to_string();
            let method = CefStringUtf16::from(&request.method()).to_string();
            let headers = read_headers(request);
            let body = read_body(request);

            let Ok(mut registry) = REGISTRY.lock() else {
                return false as _;
            };
            registry.next_id += 1;
            let id = registry.next_id;
            registry.waiting.insert(id, (self.handler.exchange.clone(), SendCallback(callback.clone())));
            registry.requests.push_back(InterceptedRequest { id, url, method, headers, body });
            if let Ok(mut own_id) = self.handler.id.lock() {
                *own_id = Some(id);
            }

            // Answer later: Godot calls `respond`, which continues the callback.
            if let Some(handle_request) = handle_request {
                *handle_request = false as _;
            }
            true as _
        }

        fn response_headers(
            &self,
            response: Option<&mut cef::Response>,
            response_length: Option<&mut i64>,
            _redirect_url: Option<&mut cef::CefStringUtf16>,
        ) {
            let Ok(exchange) = self.handler.exchange.lock() else {
                return;
            };
            let Some(result) = exchange.response.as_ref() else {
                return;
            };
            if let Some(response) = response {
                response.set_status(result.status);
                for (name, value) in &result.headers {
                    if name.eq_ignore_ascii_case("content-type") {
                        let mime = value.split(';').next().unwrap_or("").trim();
                        response.set_mime_type(Some(&mime.into()));
                        if let Some(charset) = value
                            .split(';')
                            .skip(1)
                            .filter_map(|part| part.trim().strip_prefix("charset="))
                            .next()
                        {
                            response.set_charset(Some(&charset.into()));
                        }
                    }
                    response.set_header_by_name(Some(&name.as_str().into()), Some(&value.as_str().into()), false as _);
                }
            }
            if let Some(response_length) = response_length {
                *response_length = result.body.len() as i64;
            }
        }

        fn read(
            &self,
            data_out: *mut u8,
            bytes_to_read: ::std::os::raw::c_int,
            bytes_read: Option<&mut ::std::os::raw::c_int>,
            _callback: Option<&mut cef::ResourceReadCallback>,
        ) -> ::std::os::raw::c_int {
            let Ok(mut exchange) = self.handler.exchange.lock() else {
                return false as _;
            };
            let offset = exchange.offset;
            let Some(result) = exchange.response.as_ref() else {
                return false as _;
            };
            let remaining = result.body.len().saturating_sub(offset);
            if data_out.is_null() || remaining == 0 || bytes_to_read <= 0 {
                if let Some(bytes_read) = bytes_read {
                    *bytes_read = 0;
                }
                return false as _;
            }
            let count = remaining.min(bytes_to_read as usize);
            unsafe {
                std::ptr::copy_nonoverlapping(result.body[offset..].as_ptr(), data_out, count);
            }
            exchange.offset += count;
            if let Some(bytes_read) = bytes_read {
                *bytes_read = count as _;
            }
            true as _
        }

        fn cancel(&self) {
            let id = self.handler.id.lock().ok().and_then(|id| *id);
            if let (Some(id), Ok(mut registry)) = (id, REGISTRY.lock()) {
                registry.waiting.remove(&id);
                registry.requests.retain(|request| request.id != id);
            }
        }
    }
}

wrap_scheme_handler_factory! {
    pub struct InterceptSchemeHandlerFactory {
        marker: (),
    }

    impl SchemeHandlerFactory {
        fn create(
            &self,
            _browser: Option<&mut cef::Browser>,
            _frame: Option<&mut cef::Frame>,
            _scheme_name: Option<&cef::CefString>,
            request: Option<&mut cef::Request>,
        ) -> Option<ResourceHandler> {
            let request = request?;
            let url = CefStringUtf16::from(&request.url()).to_string();
            // Returning None lets the built-in handler load the URL.
            if !is_intercepted(&url) {
                return None;
            }
            Some(InterceptResourceHandler::new(InterceptHandler::default()))
        }
    }
}

/// Registers the http, https and intercepted scheme handler factories on the shared request context.
pub fn register_on_context(context: &mut cef::RequestContext) {
    use cef::ImplRequestContext;
    let intercepted = crate::settings::get_intercepted_schemes();
    for scheme in ["http", "https"]
        .into_iter()
        .chain(intercepted.iter().map(String::as_str))
    {
        let mut factory = InterceptSchemeHandlerFactory::new(());
        context.register_scheme_handler_factory(
            Some(&scheme.into()),
            Some(&"".into()),
            Some(&mut factory),
        );
    }
}

/// Godot API for intercepted requests. All methods are static and thread-safe.
#[derive(GodotClass)]
#[class(no_init, base=Object)]
pub struct CefRequestInterceptor {
    base: Base<Object>,
}

#[godot_api]
impl CefRequestInterceptor {
    /// Replaces the set of hosts whose http, https and intercepted scheme requests are answered by Godot.
    #[func]
    fn set_hosts(hosts: PackedStringArray) {
        if let Ok(mut current) = HOSTS.write() {
            *current = hosts
                .as_slice()
                .iter()
                .map(|host| host.to_string().to_ascii_lowercase())
                .collect();
        }
    }

    /// Returns the requests received since the last call. Each is a Dictionary with
    /// `id`, `url`, `method`, `headers` (Array of `[name, value]`) and `body` (PackedByteArray).
    #[func]
    fn take_requests() -> VarArray {
        let requests: Vec<InterceptedRequest> = match REGISTRY.lock() {
            Ok(mut registry) => registry.requests.drain(..).collect(),
            Err(_) => Vec::new(),
        };
        let mut result = VarArray::new();
        for request in requests {
            let mut headers = VarArray::new();
            for (name, value) in request.headers {
                let pair = PackedStringArray::from(&[GString::from(&name), GString::from(&value)]);
                headers.push(&pair.to_variant());
            }
            let mut dict = VarDictionary::new();
            dict.set("id", request.id);
            dict.set("url", &GString::from(&request.url));
            dict.set("method", &GString::from(&request.method));
            dict.set("headers", &headers);
            dict.set("body", &PackedByteArray::from(request.body.as_slice()));
            result.push(&dict.to_variant());
        }
        result
    }

    /// Answers a request. `headers` is an Array of `[name, value]`. Returns false if the
    /// request is unknown, already answered or cancelled. Callable from any thread.
    #[func]
    fn respond(id: i64, status: i32, headers: VarArray, body: PackedByteArray) -> bool {
        let Some((exchange, callback)) = REGISTRY
            .lock()
            .ok()
            .and_then(|mut registry| registry.waiting.remove(&id))
        else {
            return false;
        };
        let headers = headers
            .iter_shared()
            .filter_map(|pair| pair.try_to::<PackedStringArray>().ok())
            .filter(|pair| pair.len() == 2)
            .map(|pair| {
                (
                    pair.as_slice()[0].to_string(),
                    pair.as_slice()[1].to_string(),
                )
            })
            .collect();
        if let Ok(mut exchange) = exchange.lock() {
            exchange.response = Some(Response {
                status,
                headers,
                body: body.to_vec(),
            });
        }
        use cef::ImplCallback;
        callback.0.cont();
        true
    }
}
