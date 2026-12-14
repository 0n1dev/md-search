#!/usr/bin/env bash
# Simulates teammates pushing note changes while `mds` indexes and searches a clone.
# usage: scripts/git_sim.sh <mds.exe> <work dir> <watch|nowatch> [notes=5000]
# changes pushed: 20% edited, 4% new, 2% deleted, 2% moved
set -e
M=$(realpath "$1"); W=$2; MODE=$3; N=${4:-5000}
rm -rf "$W"; mkdir -p "$W"; cd "$W"; W=$(pwd)
git init -q --bare origin.git
git clone -q origin.git alice 2>/dev/null
python -I "$(dirname "$M")/../../scripts/gen_md.py" alice/notes $N
(cd alice && git add -A && git -c user.name=alice -c user.email=a@x commit -qm init && git push -q origin HEAD:main 2>/dev/null)
git clone -q -b main origin.git me 2>/dev/null
cd me; $M index; cd ..

# alice: 1000 edits, 200 new, 100 deleted, 100 moved
python -I - alice/notes $N <<'PY'
import os, sys, random
r = sys.argv[1]; n = int(sys.argv[2]); random.seed(7)
E, A, D = n // 5, n // 25, n // 50
f = lambda i: f"{r}/area{i%20}/sub{i%7}/note {i}.md"
for i in range(0, E): open(f(i), "a", encoding="utf-8").write(f"\nalice수정 editmark{i}\n")
os.makedirs(f"{r}/new", exist_ok=True)
for i in range(A): open(f"{r}/new/new {i}.md", "w", encoding="utf-8").write(f"# new {i}\n신규문서 newmark{i} [[note {i}]]\n")
for i in range(E, E + D): os.remove(f(i))
os.makedirs(f"{r}/moved", exist_ok=True)
for i in range(E + D, E + 2 * D): os.rename(f(i), f"{r}/moved/note {i}.md")
PY
(cd alice && git add -A && git -c user.name=alice -c user.email=a@x commit -qm change && git push -q origin HEAD:main 2>/dev/null)

cd me
if [ "$MODE" = watch ]; then $M watch --debounce 300 > ../watch.log 2>&1 & WP=$!; until grep -q "initial sync" ../watch.log; do sleep 0.2; done; fi
# search continuously during the pull; record latency of each search
( while [ ! -f ../stop ]; do s=$(date +%s%N); $M search -n 3 editmark5 alice수정 > /dev/null 2>>../search.err; e=$(date +%s%N); echo $(( (e-s)/1000000 )) >> ../lat.txt; done ) &
SP=$!
sleep 1
s=$(date +%s%N); git pull -q 2>/dev/null; e=$(date +%s%N); echo "git pull: $(( (e-s)/1000000 ))ms"
sleep 4; touch ../stop; wait $SP 2>/dev/null || true
if [ "$MODE" = watch ]; then echo "--- watch memory: $(powershell -NoProfile -Command "(Get-Process -Id (Get-Process mds | Sort-Object StartTime | Select-Object -First 1).Id).WorkingSet64/1MB" | tr -d "\r") MB"; kill $WP; echo "--- watch log"; cat ../watch.log; fi
echo "--- search latency during pull (ms): n=$(wc -l < ../lat.txt) min=$(sort -n ../lat.txt | head -1) median=$(sort -n ../lat.txt | awk '{a[NR]=$1} END{print a[int(NR/2)+1]}') max=$(sort -n ../lat.txt | tail -1)"
[ -s ../search.err ] && { echo "--- search errors"; sort ../search.err | uniq -c | head; }
echo "--- verify"
$M index
echo "files on disk: $(find notes -name '*.md' | wc -l)"
E=$((N/5)); A=$((N/25)); D=$((N/50))
echo "expected on disk: $((N + A - D))"
echo "edited  (editmark$((E-1))):  $($M search --no-sync -n 1 editmark$((E-1)) | sed -n 3p)"
echo "new     (newmark$((A-1))):   $($M search --no-sync -n 1 newmark$((A-1)) | sed -n 3p)"
echo "deleted (note $((E+1))):    $($M read "note $((E+1))" 2>&1 | head -1)"
echo "moved   (note $((E+D+1))):    $($M read "note $((E+D+1))" 2>&1 | head -1)"
