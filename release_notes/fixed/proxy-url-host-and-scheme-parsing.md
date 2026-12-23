http_client: Reject proxy URLs without a host (such as `socks5://` or
`socks5h:///path`) in `read_proxy_from_env`, `HttpClientWithProxy::new`, and
`HttpClientWithUrl::new` so invalid entries fall back to later proxy variables.
Treat `://` after a path, query, fragment, or colon as part of a scheme-less
address instead of a scheme separator.
