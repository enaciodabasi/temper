# syntax=docker/dockerfile:1
# temper with a pinned C/C++ toolchain (R35). Every version comes from docker/versions.env,
# which scripts/ci.sh passes as build arguments. Targets: `dev` (toolchain plus Rust, used by
# ci.sh) and the default final stage (toolchain plus the temper binary). x86_64 only.

ARG UBUNTU_VERSION
FROM ubuntu:${UBUNTU_VERSION} AS tools
ARG LLVM_VERSION GCC_VERSION CMAKE_VERSION CMAKE_SHA256 NINJA_VERSION NINJA_SHA256 CPPCHECK_VERSION \
    CPPCHECK_COMMIT
# Signing keys of apt.llvm.org and the ubuntu-toolchain-r PPA.
ARG LLVM_KEY=6084F3CF814B57C1CF12EFD515CF4D18AF4F7421
ARG PPA_KEY=60C317803A41BA51845E371A1E9377A2BA9EF27F
ENV DEBIAN_FRONTEND=noninteractive
SHELL ["/bin/bash", "-euo", "pipefail", "-c"]

RUN : "${LLVM_VERSION:?}" "${GCC_VERSION:?}"; \
    apt-get update; \
    apt-get install -y --no-install-recommends ca-certificates curl git gnupg make python3 unzip util-linux valgrind; \
    # Trust only the pinned key, even if the download holds others.
    key() { curl -fsSL "$1" | gpg -q --no-default-keyring --keyring /tmp/keys.gpg --import; \
        gpg -q --no-default-keyring --keyring /tmp/keys.gpg --export "$3" >"$2"; \
        [[ -s $2 ]] || { echo "key $3 not found at $1"; exit 1; }; }; \
    key https://apt.llvm.org/llvm-snapshot.gpg.key /usr/share/keyrings/llvm.gpg "$LLVM_KEY"; \
    key "https://keyserver.ubuntu.com/pks/lookup?op=get&search=0x$PPA_KEY" /usr/share/keyrings/toolchain.gpg "$PPA_KEY"; \
    . /etc/os-release; \
    echo "deb [signed-by=/usr/share/keyrings/llvm.gpg] https://apt.llvm.org/$VERSION_CODENAME/ llvm-toolchain-$VERSION_CODENAME-$LLVM_VERSION main" \
        > /etc/apt/sources.list.d/llvm.list; \
    echo "deb [signed-by=/usr/share/keyrings/toolchain.gpg] https://ppa.launchpadcontent.net/ubuntu-toolchain-r/test/ubuntu $VERSION_CODENAME main" \
        > /etc/apt/sources.list.d/toolchain.list; \
    apt-get update; \
    apt-get install -y --no-install-recommends "clang-$LLVM_VERSION" "clang-tidy-$LLVM_VERSION" \
        "clang-format-$LLVM_VERSION" "llvm-$LLVM_VERSION" "libclang-rt-$LLVM_VERSION-dev" \
        "gcc-$GCC_VERSION" "g++-$GCC_VERSION"; \
    rm -rf /var/lib/apt/lists/* /tmp/keys.gpg*; \
    for t in clang clang++ clang-tidy clang-format llvm-profdata llvm-cov llvm-symbolizer; do \
        ln -s "/usr/bin/$t-$LLVM_VERSION" "/usr/local/bin/$t"; done; \
    for t in gcc g++ gcov; do ln -s "/usr/bin/$t-$GCC_VERSION" "/usr/local/bin/$t"; done; \
    ln -s gcc /usr/local/bin/cc; ln -s g++ /usr/local/bin/c++

RUN curl -fsSLo /tmp/cmake.tgz "https://github.com/Kitware/CMake/releases/download/v$CMAKE_VERSION/cmake-$CMAKE_VERSION-linux-x86_64.tar.gz"; \
    echo "$CMAKE_SHA256  /tmp/cmake.tgz" | sha256sum -c -; \
    tar -xzf /tmp/cmake.tgz -C /opt; \
    ln -s /opt/cmake-"$CMAKE_VERSION"-linux-x86_64/bin/{cmake,ctest} /usr/local/bin/; \
    curl -fsSLo /tmp/ninja.zip "https://github.com/ninja-build/ninja/releases/download/v$NINJA_VERSION/ninja-linux.zip"; \
    echo "$NINJA_SHA256  /tmp/ninja.zip" | sha256sum -c -; \
    unzip -q /tmp/ninja.zip -d /usr/local/bin; \
    rm /tmp/cmake.tgz /tmp/ninja.zip

RUN git clone -q --depth 1 --branch "${CPPCHECK_VERSION:?}" https://github.com/danmar/cppcheck.git /tmp/cppcheck; \
    [[ $(git -C /tmp/cppcheck rev-parse HEAD) == "${CPPCHECK_COMMIT:?}" ]] || { echo "cppcheck tag moved"; exit 1; }; \
    cmake -S /tmp/cppcheck -B /tmp/cppcheck/build -G Ninja -DCMAKE_BUILD_TYPE=Release \
        -DUSE_MATCHCOMPILER=ON -DHAVE_RULES=OFF -DBUILD_GUI=OFF -DBUILD_TESTS=OFF; \
    cmake --build /tmp/cppcheck/build; \
    cmake --install /tmp/cppcheck/build; \
    rm -rf /tmp/cppcheck

FROM tools AS dev
ARG RUST_VERSION
ENV RUSTUP_HOME=/usr/local/rustup CARGO_HOME=/usr/local/cargo PATH=/usr/local/cargo/bin:$PATH
RUN url=https://static.rust-lang.org/rustup/dist/x86_64-unknown-linux-gnu/rustup-init; \
    curl -fsSLo /tmp/rustup-init "$url"; \
    echo "$(curl -fsSL "$url.sha256" | cut -d' ' -f1)  /tmp/rustup-init" | sha256sum -c -; \
    chmod +x /tmp/rustup-init; \
    /tmp/rustup-init -y -q --no-modify-path --profile minimal \
        --default-toolchain "${RUST_VERSION:?}" -c rustfmt,clippy; \
    rm /tmp/rustup-init

FROM dev AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src src
RUN cargo build --release --locked

FROM tools
COPY --from=build /src/target/release/temper /usr/local/bin/temper
COPY LICENSE /usr/share/doc/temper/LICENSE
WORKDIR /work
