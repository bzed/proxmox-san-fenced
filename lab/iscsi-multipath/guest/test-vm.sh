#!/bin/bash
# Runs on the pve-node VM (piped by 50-test-vm.sh): create the test VM on the
# SAN storage from the Debian genericcloud image, with a service that writes
# 1 MiB with O_DIRECT + fsync once per second.
# Environment: VMID VM_NAME RAM_MIB CORES DISK_GIB PVE_STORAGE IMAGE_URL IMAGE_NAME
# Safe to repeat: a complete VM is only started, an incomplete one is rebuilt.
set -euo pipefail
: "${VMID:?}" "${VM_NAME:?}" "${RAM_MIB:?}" "${CORES:?}" "${DISK_GIB:?}"
: "${PVE_STORAGE:?}" "${IMAGE_URL:?}" "${IMAGE_NAME:?}"

if qm status "$VMID" >/dev/null 2>&1; then
    # The cloud-init drive is set last: without it a previous run failed
    # half way (for example storage missing) and the VM is rebuilt.
    if qm config "$VMID" | grep -q '^ide2:'; then
        echo "VM $VMID exists"
        qm status "$VMID" | grep -q running || qm start "$VMID"
        exit 0
    fi
    echo "VM $VMID is incomplete, destroying it"
    qm stop "$VMID" --timeout 10 2>/dev/null || true
    qm destroy "$VMID" --purge
fi

# The lab key to reach the VM from the node (never the host key).
[[ -f /root/.ssh/lab_ed25519 ]] || ssh-keygen -q -t ed25519 -N '' -C test-vm -f /root/.ssh/lab_ed25519
cp /root/.ssh/lab_ed25519.pub /root/lab_ed25519.pub
KEY=$(cat /root/lab_ed25519.pub)

mkdir -p /var/tmp/img /var/lib/vz/snippets
cd /var/tmp/img
curl -fsSL --retry 3 -O "$IMAGE_URL/$IMAGE_NAME"
curl -fsSL --retry 3 "$IMAGE_URL/SHA512SUMS" | awk -v n="$IMAGE_NAME" '$2 == n' | sha512sum -c -

cat >/var/lib/vz/snippets/test-vm-user.yaml <<EOC
#cloud-config
hostname: $VM_NAME
disable_root: false
ssh_pwauth: false
users:
  - name: root
    ssh_authorized_keys:
      - $KEY
write_files:
  - path: /usr/local/bin/diskload.sh
    permissions: '0755'
    content: |
      #!/bin/sh
      while :; do
        dd if=/dev/urandom of=/var/tmp/load bs=64k count=16 oflag=direct conv=fsync 2>/dev/null
        sleep 1
      done
  - path: /etc/systemd/system/diskload.service
    content: |
      [Unit]
      Description=Continuous small write load on root disk
      [Service]
      ExecStart=/usr/local/bin/diskload.sh
      Restart=always
      [Install]
      WantedBy=multi-user.target
runcmd:
  - [systemctl, daemon-reload]
  - [systemctl, enable, --now, diskload.service]
EOC

qm create "$VMID" --name "$VM_NAME" --memory "$RAM_MIB" --cores "$CORES" --cpu host \
    --net0 virtio,bridge=vmbr0 --scsihw virtio-scsi-single --serial0 socket --vga serial0 \
    --ostype l26 --agent 0
qm disk import "$VMID" "/var/tmp/img/$IMAGE_NAME" "$PVE_STORAGE"
qm set "$VMID" --scsi0 "$PVE_STORAGE:vm-$VMID-disk-0" --boot order=scsi0
qm disk resize "$VMID" scsi0 "${DISK_GIB}G" || echo "note: disk resize to ${DISK_GIB}G skipped"
qm set "$VMID" --ide2 local:cloudinit --ciuser root --sshkeys /root/lab_ed25519.pub \
    --ipconfig0 ip=dhcp --cicustom user=local:snippets/test-vm-user.yaml --onboot 1
qm start "$VMID"
sleep 5
qm status "$VMID"
test -f "/var/run/qemu-server/$VMID.pid"
