#!/bin/sh
qemu-system-x86_64 \
  -enable-kvm -m 2048 -cpu host -smp 2 \
  -bios /usr/share/edk2/x64/OVMF.4m.fd \
  -boot d \
  -cdrom aoboshi.iso \
  -drive file=test-disk.qcow2,format=qcow2 \
  -virtfs local,path=$(pwd),mount_tag=hostdir,security_model=none,id=hostdir \
  -monitor stdio
