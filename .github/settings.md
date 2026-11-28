# Settings the workflows rely on

## Environments

Settings › Environments.

| Environment | Deployment branches and tags | Secrets |
|---|---|---|
| `release` | The branch `main`, and tags matching `v*` | `GH_APP_ID`, `GH_PRIVATE_KEY` |

`release.yml` runs on `main`; the announce job of `binaries.yml` runs on the
release's tag. Once the environment holds the two secrets, delete the
repository secrets of the same names: a repository secret can be read by a
workflow on any branch.

## Rules

Settings › Rules › Rulesets.

- **Tags `v*`**: restrict creations, updates and deletions, with the Robot App
  as the only bypass. Release tags then come only from `release.yml`, which
  tags commits on `main`.
- **Branch `main`**: require a pull request with an approving review, and
  block force pushes and deletions.

Leave immutable releases off: the archives are attached after a release is
published.

Settings › Actions › General: workflow permissions read-only by default, and
Actions may not create or approve pull requests.
