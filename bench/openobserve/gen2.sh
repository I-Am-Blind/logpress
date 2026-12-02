#!/usr/bin/env bash
# 100 GiB of OpenObserve's k8s_gen.py, CORRECTED.
#
# Their generator calls random.seed(42) at module scope, and their README
# recommends running many copies in parallel for throughput. Those two facts
# together mean every parallel process emits the byte-identical stream: the
# first run of this benchmark produced six exact copies of one 16.7 GB stream
# and called it 100 GB. Verified by sampling at 1/6 offsets -- identical
# records, including the embedded wall-clock timestamp.
#
# k8s_gen_seeded.py differs from theirs on exactly one line, taking the seed
# from K8S_GEN_SEED. This is a fix to their harness rather than a deviation
# from it: without it, "multiple parallel generators" does not do what the
# phrase says.
set -u
cd "${GEN_DIR:-$(dirname "$0")/gen}"
TOTAL=$((100 * 1024 * 1024 * 1024))
PARTS=6
EACH=$((TOTAL / PARTS))
for i in $(seq 1 $PARTS); do
  ( K8S_GEN_SEED=$((41 + i)) python3 k8s_gen_seeded.py 2>/dev/null \
      | head -c "$EACH" > "part-$i.jsonl" ) &
done
wait
echo "generation done"
ls -la part-*.jsonl
df -h /mnt | tail -1
