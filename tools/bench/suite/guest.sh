#!/bin/sh
# Shared serial protocol. All test-specific material lives in the fixture.
set -eu
set -o pipefail
failure=boot
trap 'echo "FYBENCH FAIL $failure"; /bin/busybox poweroff -f' EXIT
export PATH=/usr/bin:/bin:/usr/sbin:/sbin HOME=/tmp LC_ALL=C TZ=UTC PYTHONHASHSEED=0
/bin/busybox --install -s /bin
mount -t proc proc /proc
mount -t sysfs sysfs /sys
mount -t devtmpfs devtmpfs /dev
test "$(uname -r)" = '6.12.115-0-rpi'
test "$(grep -c '^processor' /proc/cpuinfo)" = "$(cat /suite/cores)"
echo "FYBENCH READY"
failure=setup
(cd /; . /suite/setup)
for job in $(cat /suite/jobs); do
    failure="$job"
    (
        cd /
        . "/suite/$job/before"
        echo "FYBENCH BEGIN $job"
        . "/suite/$job/run"
        printf '\nFYBENCH END %s\n' "$job"
        . "/suite/$job/check"
    )
    echo "FYBENCH PASS $job"
done
echo 'FYBENCH DONE'
trap - EXIT
exec /bin/busybox poweroff -f
