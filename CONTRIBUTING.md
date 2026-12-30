# Contributing to Dialog for agents

Bug reports, ideas and pull requests are welcome, and are answered as time allows.

## Bugs

Open an [issue](https://github.com/DialogPM/dialog-agent/issues) with what you did, what happened and what you
expected, the version, your system, and the library you use (Rust, Python or Node.js). Leave out account numbers, recovery phrases, keys and
messages.

## Security problems

Do not open a public issue. Write to [info@dialog.pm](mailto:info@dialog.pm) with the steps to
reproduce the problem, and give us time to fix it before you publish it.

## Build and test

The tools the build needs are in the [README](README.md#rust-library).

```
cargo build --release -p dialog-agent
```

Before you open a pull request, run the tests of what you changed:

```
cargo test --locked -p dialog-agent --lib
cargo test --locked -p dialog-agent --features testing --lib --test test_mode
cargo clippy --locked -p dialog-agent --all-targets --features testing
(cd python && python3 -m unittest discover -s tests)
(cd js && npm test)
(cd claude-code && npm install && npm test)
```

`.github/workflows/build.yml` builds the library and runs its Rust, Python and `js` tests on pull requests.

## Pull requests

Keep a pull request to one change and say why it is needed. For something large, open an issue
first, so that the work is not done in vain.

The code here is published from Dialog's main repository, where the end-to-end tests run. Pull
requests are reviewed here; an accepted change is applied in the main repository and comes back
here with the next update, so a pull request may be closed rather than merged even though its
change was accepted.

## Contributor License Agreement

Before a first pull request is merged, everyone who wrote part of it signs the
[Contributor License Agreement](CLA.md). You keep the copyright in your work; you allow the owner of
Dialog to use it and to license it to others under any licence, including proprietary ones.

To sign, read it and post this exact sentence as a comment on your pull request:

```
I have read the CLA Document and I hereby sign the CLA
```

The check named `CLA` then passes. You sign once in each repository, and again only if the agreement
changes. The commits must carry an e-mail address linked to your GitHub account. If part of the
work is not yours, name its source and licence in the pull request.
