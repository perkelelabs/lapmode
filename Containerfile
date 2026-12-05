FROM registry.fedoraproject.org/fedora:45

RUN dnf install -y --setopt=install_weak_deps=False \
        cargo \
        rustc \
    && dnf clean all

WORKDIR /src
