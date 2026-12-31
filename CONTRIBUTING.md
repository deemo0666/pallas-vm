# Contributing

[中文](#参与贡献)

Bug reports, measurements and pull requests are welcome.

**Before you open a pull request**
- For anything larger than a fix, open an issue first, so that we can agree on the approach.
- Build the images and run the service tests on a Mac (see "Runtime source" in the README). Say in the pull request which device or Mac you tested on.
- For a change in speed or memory, give the numbers before and after.
- Do not copy code from projects whose license does not allow it here, and name the source of anything you did not write.

**What happens to it.** Accepted changes are merged here and stay here. Pallas Agent is built from its own copy of `runtime/`, so a merged change does not automatically reach the app. When that copy changes, it is merged into this repository and your work is kept.

**License.** Your contribution is published under the license of the part you change: GPL-2.0-or-later for `runtime/`, GPL-2.0 for QEMU, MIT for scripts. You keep your copyright. If we want to use it in Pallas Agent, which has closed parts, we will ask you first.

## 参与贡献

欢迎报告问题、提供测量数据和提交 PR。

**提 PR 之前**
- 比修 bug 更大的改动，请先开 issue，商量好做法。
- 在 Mac 上制作镜像并跑命令服务的测试（见 README 的「运行时源码」），在 PR 里写明用什么设备测的。
- 改动涉及速度或内存的，请附上前后数字。
- 不要搬用授权不允许的代码；不是自己写的部分请注明来源。

**合并之后。** 接受的改动合并在这里，也留在这里。Pallas Agent 用的是它自己那份 `runtime/`，所以合并的改动不会自动进入 App。那一份更新时会合并到本仓库，你的改动会保留。

**授权。** 你的改动按所改部分的许可证发布：`runtime/` 是 GPL-2.0-or-later，QEMU 是 GPL-2.0，脚本是 MIT。版权仍归你。如果我们想把它用进含有闭源部分的 Pallas Agent，会先征得你同意。
