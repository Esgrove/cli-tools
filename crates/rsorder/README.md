# cli-tools-rsorder

Check the order of items in Rust source files against the rule in
[`.agents/rules/code-organization.md`](../../.agents/rules/code-organization.md).

The library parses each file with `syn` and reports every item that comes after an item it should precede,
at file scope, in inline modules, and in inherent impl blocks.
Everything from the first `#[cfg(test)]` module onward is left out of the check.

```shell
cargo test -p cli-tools-rsorder
```
