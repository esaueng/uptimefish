# Contributing

## Sign your commits (DCO)

Every commit needs a `Signed-off-by` trailer whose email matches the commit
author, certifying the [Developer Certificate of Origin](https://developercertificate.org/):

```sh
git commit -s
```

To fix the last commit, run `git commit --amend -s --no-edit`. For a whole
branch, run `git rebase --signoff main`.

## Public identity

Commit with your public GitHub name and your GitHub noreply address
(`<id>+<login>@users.noreply.github.com`). The `commit-privacy` check rejects
private identities on protected accounts.
