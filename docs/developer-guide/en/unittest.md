# Write and run unit tests

C++ unit tests use Google Test and explicit Bazel `cc_test` targets. The current checkout contains one allocator test under `unittest/oblib/`.

## Build tests on Linux

```bash
./build.py init
./build.py build --sanity //unittest/oblib:test_jemalloc_hook
```

`build` compiles and links the tests without running them. The jemalloc hook test requires `--sanity`, which enables the bundled jemalloc backend. Test binaries appear under `build/bin/` in their target's package directory.

List the checked-in test targets with:

```bash
./build.py query 'kind(cc_test, //unittest/...)'
```

## Run a test

```bash
./build.py test --sanity //unittest/oblib:test_jemalloc_hook --test_output=errors
```

## Test coverage

Add unit tests only for the internal Rust implementation. Validate C++ and Rust FFI or CXX bridge layers through integration tests, mysqltest cases, or actual execution instead of adding C++ unit tests.

SQL integration tests use the separate [mysqltest workflow](mysqltest.md). Record the exact build or test targets used in the pull-request description.
