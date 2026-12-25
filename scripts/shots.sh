#!/bin/sh
# Temporary: removed before merge.
set -u
out=$PWD/shots; mkdir -p "$out"
sudo systemsetup -setremotelogin on || sudo launchctl load -w /System/Library/LaunchDaemons/ssh.plist
mkdir -p ~/.ssh; chmod 700 ~/.ssh
ssh-keygen -q -t ed25519 -N '' -f ~/.ssh/demo_ed25519
cat ~/.ssh/demo_ed25519.pub >>~/.ssh/authorized_keys; chmod 600 ~/.ssh/authorized_keys
printf 'Host build-box\n  HostName localhost\n  IdentityFile ~/.ssh/demo_ed25519\n  StrictHostKeyChecking accept-new\n' >>~/.ssh/config
sleep 2
sh scripts/demo.sh --no-open
demo=/tmp/gitsync-demo
config="$demo/home/Library/Application Support/GitSync/config.json"
python3 - "$demo" <<'PY'
import subprocess,sys
d=sys.argv[1]+"/mac/Developer/"
def g(r,*a): subprocess.run(["git","-c","user.name=D","-c","user.email=d@example.com","-C",d+r,*a],check=True)
g("blog","branch","draft/post","main")
w=d+"../blog-wt"
g("blog","worktree","add","-q",w,"draft/post")
subprocess.run(["git","-c","user.name=D","-c","user.email=d@example.com","-C",w,"commit","-q","--allow-empty","-m","x"],check=True)
g("blog","worktree","remove",w)
PY
for theme in Dark Light; do
  name=status-page; [ $theme = Light ] && name=api-gateway
  export GITSYNC_DEBUG_SELECT=$name
  python3 - "$config" "$theme" <<'PY'
import json,sys
p,t=sys.argv[1:]; c=json.load(open(p)); c.setdefault("settings",{})["theme"]=t; json.dump(c,open(p,"w"))
PY
  for target in panel panel:remote:build-box; do
    pick=$name; [ $target = panel ] && pick=none
    HOME=$demo/home GITSYNC_DEBUG_SELECT=$pick GITSYNC_DEBUG_OPEN=$target GITSYNC_DEBUG_PIN=1 dist/GitSync.app/Contents/MacOS/gitsync 2>"$out/$theme-$(printf %s "$target" | tr : -).log" &
    pid=$!
    sleep 14
    screencapture -x "$out/$theme-$(printf %s "$target" | tr : -).png"
    kill $pid; wait $pid 2>/dev/null
  done
done
ls -la "$out"
