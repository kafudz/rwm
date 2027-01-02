# Dependency audit exceptions

CI runs `cargo audit` and ignores the three advisories below. All of them are
against `users` 0.10.0, which rwm does not depend on directly:

    rwm -> pam 0.8.0 (feature "client") -> users 0.10.0

`cargo tree -i users` shows the current path. rwm needs the "client" feature
for `pam::Client`, and that feature is what pulls in `users`.

## Reachable code

In pam 0.8.0 the only use of `users` is `Client::initialize_environment`
(`users::get_user_by_name` and the returned record's name, home and shell). It
is called from `Client::open_session` and nowhere else. The screen locker
(`src/locker.rs`, `pam_authenticate`) calls only `with_password`,
`conversation_mut` and `authenticate`, so rwm never runs that code. It is
still compiled and linked.

## Exceptions

| Advisory | Problem | Upstream report | Why it is accepted |
| --- | --- | --- | --- |
| RUSTSEC-2025-0040 | `root` appended to group listings | ogham/rust-users#44 | No group is ever listed. |
| RUSTSEC-2023-0059 | Unaligned pointer read (unsound) | ogham/rust-users#55 | The only call is a user lookup by name, which rwm never reaches. |
| RUSTSEC-2023-0040 | `users` is unmaintained | none | No patched release exists. |

Owner: repository maintainer.
Last reviewed: 2027-01-02. Next review: 2027-04-02.

Remove all three when `pam` stops depending on `users`, or when rwm moves to a
PAM binding that does not.

## When updating `pam` or calling new PAM functions

1. Run `cargo tree -i users`. If it finds nothing, delete the exceptions here
   and the `--ignore` flags in `.github/workflows/ci.yml`.
2. Search the new `pam` source for `users::` and update "Reachable code".
3. Calling `open_session` makes the lookup reachable: review all three again.
