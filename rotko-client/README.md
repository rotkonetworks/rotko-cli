# rotko-client

Proto-typed Rust client for the [Rotko Cloud API](https://api.rotko.net).

```toml
rotko-client = "0.1"
```

The library speaks the committed `rotko.v1` protobuf (`proto/rotko/v1/cloud.proto`). Generated Rust is in `src/gen/` and is part of the crate. Regenerate it with:

```sh
cargo run -p rotko-client --features proto-gen --bin rotko-proto-gen
```

`rotko-proto-gen` is not built unless the `proto-gen` feature is enabled.

Sign-in uses an SSH key (`ssh-keygen -Y sign -n rotko.net`). Payment helpers can record a Zcash payment or call `zcli`. This crate does not publish the `rotko` CLI.
