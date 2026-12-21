# Request Interception

`CefRequestInterceptor` answers `http://` and `https://` requests to registered hosts from Godot instead of the network. It applies to every browser and frame, because the handler is registered on the shared request context. Requests to other hosts are loaded normally.

To serve pages from your own scheme, list it in the project setting `godot_cef/advanced/intercepted_schemes` (for example `app`). The scheme is registered as a standard, secure scheme in every CEF process, so a page loaded from `app://app.local/` has the origin `app://app.local`, and its requests to registered hosts are queued like http and https requests. The setting is read when CEF starts.

All methods are static.

| Method | Description |
|---|---|
| `set_hosts(hosts: PackedStringArray)` | Replaces the set of intercepted hosts (compared in lower case). |
| `take_requests() -> Array` | Returns the requests received since the last call. Each is a Dictionary with `id: int`, `url: String`, `method: String`, `headers: Array` of `PackedStringArray([name, value])` and `body: PackedByteArray`. |
| `respond(id: int, status: int, headers: Array, body: PackedByteArray) -> bool` | Answers a request. `headers` is an Array of `PackedStringArray([name, value])`; `Content-Type` also sets the MIME type and charset. Returns `false` if the request is unknown, already answered or cancelled. May be called from any thread. |

```gdscript
func _ready():
    CefRequestInterceptor.set_hosts(PackedStringArray(["app.local"]))

func _process(_delta):
    for request in CefRequestInterceptor.take_requests():
        var body := "hello".to_utf8_buffer()
        CefRequestInterceptor.respond(request.id, 200, [PackedStringArray(["Content-Type", "text/plain"])], body)
```

A request stays pending until it is answered or the browser cancels it (for example, on navigation).
