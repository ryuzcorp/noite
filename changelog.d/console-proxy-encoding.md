### Fixed

- Console instance requests no longer show compressed bytes as the response: the console proxy leaves content negotiation with the runtime and drops the stale `Content-Length` of a decoded body. Responses over 512 bytes, which the runner compresses, were affected, so lists such as projects broke while small responses worked.
