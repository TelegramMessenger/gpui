gpui_platform_apple: Keep one stored credential per key in
`App::write_credentials`, and delete every item for the key in
`App::delete_credentials`. Applications that store multiple usernames under one
key on macOS or iOS must [give each credential its own key](#migration) before
calling `App::write_credentials` or `App::delete_credentials`.

## Use one key per credential on macOS and iOS

This change affects macOS and iOS applications that store more than one username
under the same key (for example via `App::write_credentials_if_not_exists`) and
also call `App::write_credentials` or `App::delete_credentials` for that key.
Applications that already store at most one credential per key do not need to
change.

A successful `App::write_credentials(key, username, password)` now removes every
other username stored under `key` (for example, writing `"bob"` after adding
`"alice"` and `"bob"` under a shared key removes `"alice"`), and
`App::delete_credentials(key)` removes all items stored under `key`.
`App::write_credentials_if_not_exists` itself is unchanged: items for the same
key under different usernames still do not conflict until
`App::write_credentials` or `App::delete_credentials` is called on that key.

Before, an application could store multiple usernames under one shared key:

```rust
cx.write_credentials_if_not_exists("com.example.myapp:service", "alice", alice_secret)
    .await?;
cx.write_credentials_if_not_exists("com.example.myapp:service", "bob", bob_secret)
    .await?;
// Writing "bob" under the shared key now removes "alice":
cx.write_credentials("com.example.myapp:service", "bob", rotated_bob_secret)
    .await?;
```

To keep both credentials after upgrading, assign each account its own stable,
application-specific key (without including secrets in the key):

```rust
cx.write_credentials_if_not_exists("com.example.myapp:service:alice", "alice", alice_secret)
    .await?;
cx.write_credentials_if_not_exists("com.example.myapp:service:bob", "bob", bob_secret)
    .await?;
cx.write_credentials("com.example.myapp:service:bob", "bob", rotated_bob_secret)
    .await?;
```

Because `App::read_credentials(key)` reads only by `key` and cannot select a
specific username, migrate any existing multi-username entries out of the shared
key before your first `App::write_credentials` or `App::delete_credentials` call
on it. Re-save each account under its dedicated key through your application's
own session or re-authentication flow, or read and copy the existing items per
account directly with Apple's Security framework before overwriting or deleting
the legacy shared key.
