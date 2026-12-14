# @noitenow/cli

Deploy a CI-built `dist` to [Noite](https://noite.now) over Git smart-HTTP — zero server build. Same auth as `git push` (Basic `git` + a grant bearer carrying `project:deploy`, never force).

```sh
bun add -g @noitenow/cli   # or: npm i -g @noitenow/cli
bunx @noitenow/cli deploy --slug <slug> --url https://git.<domain> --token $NOITE_GRANT
```

Node 20+ must be on the machine that runs it (ships as a plain Node bundle — Bun works too). Full reference — flags, environment fallbacks, the GitHub Actions workflow, outputs and PR comments — lives in the docs: <https://noite.now/reference/cli>.

```sh
export NOITE_RUNNER_URL=https://api.<domain> NOITE_GRANT=<grant>
noite project list
noite project deploy --project <id> --sha <sha>
noite sandbox open --project <id> --sha <sha>
```

`noite project`, `noite sandbox`, `noite replay`, `noite ci` and `noite doctor` talk to the runner's canonical `/api/v1` API with the `NOITE_GRANT` bearer (never a flag, so it stays out of argv and shell history). `noite init`, `noite admin` and `noite grant` run on the server over the local admin socket — see [the CLI reference](https://noite.now/reference/cli#the-runner-api-from-a-terminal).
