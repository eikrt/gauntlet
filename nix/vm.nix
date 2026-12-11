# The guest for gauntlet's micro-VM backend (gauntlet.agent.sandbox = "vm").
#
# Builds a kernel and a small initrd: busybox, the modules for virtio, 9p,
# and overlayfs, and an /init that mounts the host's /nix/store (read-only),
# the project and gauntlet's own binary over 9p, sets up the network if
# there is one, and execs `gauntlet __vm-agent`, which runs the agent's
# commands sent over a virtio-serial port. Everything the guest runs (bash,
# git, cargo, ...) comes from the host's store, so it has your tools.
#
# gauntlet builds this itself (`nix build --impure --expr ...`); you can also
# build it by hand and point gauntlet.agent.vm = { kernel, initrd } at it.
{ pkgs }:
let
  kernel = pkgs.linuxPackages.kernel;
  modules = pkgs.makeModulesClosure {
    # The modules live in their own output.
    kernel = kernel.modules;
    rootModules = [ "virtio_mmio" "virtio_pci" "virtio_console" "virtio_net" "9p" "9pnet_virtio" "overlay" ];
    firmware = pkgs.emptyDirectory; # none needed; it must be a directory
    allowMissing = true;
  };
  busybox = pkgs.busybox.override { enableStatic = true; };
  init = pkgs.writeScript "gauntlet-vm-init" ''
    #!/bin/sh
    export PATH=/bin
    mkdir -p /proc /sys /dev /tmp /run /etc /nix/store /gauntlet
    mount -t proc proc /proc
    mount -t sysfs sys /sys
    mount -t devtmpfs dev /dev
    mount -t tmpfs -o mode=1777 tmp /tmp
    # kmod's modprobe: the modules are xz-compressed.
    for m in virtio_mmio virtio_console virtio_net 9pnet_virtio 9p overlay; do ${pkgs.kmod}/bin/modprobe "$m" || echo "gauntlet: can't load $m"; done

    # Parameters from the kernel command line: gauntlet.<name>=<value>.
    for word in $(cat /proc/cmdline); do
      case "$word" in
        gauntlet.project=*) project="''${word#gauntlet.project=}" ;;
        gauntlet.exe=*) exe="''${word#gauntlet.exe=}" ;;
        gauntlet.system=*) system="''${word#gauntlet.system=}" ;;
        gauntlet.net=*) net="''${word#gauntlet.net=}" ;;
        gauntlet.certs=*) certs="''${word#gauntlet.certs=}" ;;
      esac
    done

    p9="trans=virtio,version=9p2000.L,msize=512000"
    mount -t 9p -o "$p9,ro,cache=loose" store /nix/store
    mkdir -p "$project"
    mount -t 9p -o "$p9" project "$project"
    mount -t 9p -o "$p9,ro" exe /gauntlet
    [ -n "$system" ] && ln -s "$system" /run/current-system
    # CA certificates for tools that look in /etc/ssl (the host's bundle).
    if [ -n "$certs" ]; then
      mkdir -p /etc/ssl/certs
      ln -s "$certs" /etc/ssl/certs/ca-certificates.crt
      ln -s "$certs" /etc/ssl/certs/ca-bundle.crt
    fi

    ip link set lo up
    if [ "$net" = "user" ] && [ -e /sys/class/net/eth0 ]; then
      ip link set eth0 up
      ip addr add 10.0.2.15/24 dev eth0
      ip route add default via 10.0.2.2
      echo "nameserver 10.0.2.3" > /etc/resolv.conf
    fi
    echo "root:x:0:0:root:/tmp:/bin/sh" > /etc/passwd

    # The virtio-serial port called "gauntlet".
    port=""
    for d in /sys/class/virtio-ports/*; do
      [ "$(cat "$d/name" 2>/dev/null)" = gauntlet ] && port="/dev/$(basename "$d")"
    done
    cd "$project"
    exec "/gauntlet/$exe" __vm-agent "$port"
  '';
  initrd = pkgs.makeInitrd {
    contents = [
      { object = init; symlink = "/init"; }
      { object = "${busybox}/bin"; symlink = "/bin"; }
      { object = "${modules}/lib/modules"; symlink = "/lib/modules"; }
    ];
  };
in
pkgs.runCommand "gauntlet-vm" { } ''
  mkdir -p $out
  ln -s ${kernel}/bzImage $out/kernel
  ln -s ${initrd}/initrd $out/initrd
''
