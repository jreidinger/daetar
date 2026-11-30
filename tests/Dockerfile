FROM registry.opensuse.org/opensuse/tumbleweed:latest

# install gnome desktop
RUN zypper --non-interactive refresh && zypper --non-interactive install --recommends -t pattern gnome gnome_basic && zypper clean --all
