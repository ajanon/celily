from image_build import Guest

# pacman tries them in order, file by file. The image may list one (only
# kernel.org, so far): a slow mirror, and the build fails. geo is Arch's
# own, behind GeoDNS: near the runner, wherever it runs.
MIRRORS = [
    "https://geo.mirror.pkgbuild.com/$repo/os/$arch",
    "https://mirrors.kernel.org/archlinux/$repo/os/$arch",
]


class Arch(Guest):
    distro = "arch"
    # Each CLI's own `images` remote: images.lxd.canonical.com for LXD,
    # images.linuxcontainers.org for Incus. Two builds of the image.
    source = "images:archlinux"

    def fix_boot(self, instance):
        # No console in a container: it fails, the system is degraded.
        instance.run(["systemctl", "mask", "console-getty.service"])

    def wait_for_network(self, instance):
        # networkd configures eth0; the boot does not wait for it.
        instance.run(["/usr/lib/systemd/systemd-networkd-wait-online", "--timeout=60"])

    def install_ca_tools(self, instance):
        # $repo and $arch are pacman's: arguments, the shell leaves them.
        script = 'printf "Server = %s\\n" "$@" > /etc/pacman.d/mirrorlist'
        instance.run(["sh", "-c", script, "sh", *MIRRORS])
        instance.run(
            [
                "pacman",
                "-Syu",
                "--noconfirm",
                "--needed",
                "ca-certificates",
                "ca-certificates-utils",
            ]
        )

    def install_test_tools(self, instance):
        # Synced by install_ca_tools.
        instance.run(["pacman", "-S", "--noconfirm", "--needed", "bash", "curl"])
