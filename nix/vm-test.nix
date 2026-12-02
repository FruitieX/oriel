# A virtual machine for tests that need a kernel of their own. Run by
# scripts/test-vm.sh, which passes the test programs.
#
# It has the kernel's virtual video codec (vicodec), which has the same
# interface as ARM hardware decoders, for crates/oriel-media/src/v4l2.rs. Its
# codec is a toy (FWHT). As root there, crates/oriel-xr/src/input.rs can make
# keyboards and mice to read.
{
  pkgs,
  media,
  xr,
}:
let
  libraries = pkgs.lib.makeLibraryPath (
    with pkgs;
    [
      ffmpeg_8
      alsa-lib
      pipewire
      systemd
    ]
  );
in
pkgs.testers.runNixOSTest {
  name = "oriel-vm";
  nodes.machine =
    { config, pkgs, ... }:
    let
      kernel = config.boot.kernelPackages.kernel;
      vicodec = pkgs.stdenv.mkDerivation {
        pname = "vicodec";
        inherit (kernel) version src;
        nativeBuildInputs = kernel.moduleBuildDependencies;
        hardeningDisable = [ "pic" ];
        # nixpkgs' kernel has no driver that needs v4l2-mem2mem either.
        buildPhase = ''
          cp drivers/media/v4l2-core/v4l2-mem2mem.c drivers/media/test-drivers/vicodec/
          echo "obj-m += v4l2-mem2mem.o" >> drivers/media/test-drivers/vicodec/Makefile
          make -C ${kernel.dev}/lib/modules/${kernel.modDirVersion}/build \
            M=$PWD/drivers/media/test-drivers/vicodec CONFIG_VIDEO_VICODEC=m modules
        '';
        installPhase = ''
          install -Dm644 -t $out \
            drivers/media/test-drivers/vicodec/{vicodec,v4l2-mem2mem}.ko
        '';
        dontConfigure = true;
        dontFixup = true;
      };
    in
    {
      boot.kernelPackages = pkgs.linuxPackages_latest;
      environment.etc."vicodec".source = vicodec;
      environment.systemPackages = [ pkgs.v4l-utils ];
      virtualisation.memorySize = 2048;
    };
  testScript = ''
    machine.wait_for_unit("multi-user.target")
    # multiplanar=1: the multi-planar interface, as ARM decoders have.
    machine.succeed(
        "modprobe -a videodev videobuf2-v4l2 videobuf2-vmalloc",
        "insmod /etc/vicodec/v4l2-mem2mem.ko",
        "insmod /etc/vicodec/vicodec.ko multiplanar=1",
    )
    print(machine.succeed("v4l2-ctl --list-devices; ls /dev/video*"))
    machine.succeed("""
      find_device() {
        for d in /dev/video*; do
          if v4l2-ctl -d $d -D | grep -q "stateful-$1"; then echo $d; fi
        done
      }
      find_device encoder > /tmp/encoder
      find_device decoder > /tmp/decoder
    """)
    print(machine.succeed("cat /tmp/encoder /tmp/decoder"))
    # Grey pictures of a known brightness, in two sizes.
    for width, height, luma in [(640, 480, 60), (1280, 720, 180), (640, 480, 120)]:
        machine.succeed(
            f"head -c {width * height * 3 // 2 * 40} /dev/zero"
            f" | tr '\\0' '\\{luma:o}' > /tmp/raw",
            f"v4l2-ctl -d $(cat /tmp/encoder)"
            f" --set-fmt-video-out=width={width},height={height},pixelformat=NV12"
            f" --stream-out-mmap --stream-mmap --stream-from=/tmp/raw"
            f" --stream-to-hdr=/tmp/{luma}.fwht",
            f"test -s /tmp/{luma}.fwht",
            f"echo {width} {luma} /tmp/{luma}.fwht >> /tmp/list",
        )
    print(machine.succeed(
        "ORIEL_TEST_VICODEC=$(cat /tmp/decoder) ORIEL_TEST_FWHT=/tmp/list RUST_BACKTRACE=1"
        " LD_LIBRARY_PATH=${libraries} timeout 60 ${media} virtual_codec --nocapture 2>&1"
    ))
    print(machine.succeed("dmesg | tail -n 20"))
    print(machine.succeed(
        "modprobe uinput; RUST_BACKTRACE=1 LD_LIBRARY_PATH=${libraries}"
        " timeout 60 ${xr} reads_keyboards --nocapture 2>&1 | tee /dev/stderr"
    ))
    machine.fail("dmesg | grep -E 'WARNING|BUG|Oops'")
  '';
}
