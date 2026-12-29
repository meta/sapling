---
sidebar_position: 2
---

# Building from source

These steps build and install `sl` and EdenFS for a single user on Ubuntu 24.04. Other Linux distributions need the equivalent packages, including GCC 14 and CMake 3.28 or newer.

1. Install the build dependencies and Rust:

   ```
   sudo apt-get update
   sudo apt-get install -y cmake curl g++ g++-14 git libclang-dev libcurl4-openssl-dev libevent-dev libgflags-dev libre2-dev libsodium-dev libssl-dev libxxhash-dev libzstd-dev make ninja-build patchelf pkg-config python3-dev python3-venv zlib1g-dev
   curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y && . ~/.cargo/env
   ```

2. Build and install `sl` (without the ISL web UI):

   ```
   git clone https://github.com/meta/sapling ~/sapling && cd ~/sapling
   make -C eden/scm sl
   install -D eden/scm/out/sl ~/.local/bin/sl
   export PATH=$HOME/.local/bin:$PATH
   ```

3. Build fbthrift's [thrift-python wheel](https://github.com/meta/fbthrift#build-with-cmake), which is needed by the EdenFS CLI `edenfsctl`. These instructions install it in a virtual environment. Keep that environment after the build, because the installed `edenfsctl` uses its Python. The `git checkout` command in the code block below picks the fbthrift commit that matches your Sapling commit, and `FB_FETCH_AS_OF` does the same for the libraries that fbthrift downloads:

   ```
   python3 -m venv ~/.local/share/edenfs-venv && . ~/.local/share/edenfs-venv/bin/activate
   pip install "cython>=3.0,<3.2" auditwheel setuptools wheel toml filelock
   git clone https://github.com/meta/fbthrift ~/fbthrift && cd ~/fbthrift
   git checkout -q "$(git rev-list -1 --before="$(git -C ~/sapling log -1 --format=%cI)" main)"
   export CC=gcc-14 CXX=g++-14
   cmake -B _build -G Ninja -DCMAKE_BUILD_TYPE=RelWithDebInfo -DTHRIFT_PYTHON=ON -DFB_FETCH_AS_OF="$(git -C ~/sapling log -1 --format=%cI)"
   cmake --build _build -j "$(nproc)" --target thrift_python_and_py3_bindings
   pip install --no-deps _build/thrift/lib/cybld/dist_self_contained/*.whl
   ```

4. In the same shell, with the virtual environment and compiler settings still active, build and install EdenFS using the same fbthrift checkout:

   ```
   cd ~/sapling
   cmake -B _build -G Ninja -DCMAKE_BUILD_TYPE=RelWithDebInfo -DENABLE_THRIFT_PYTHON=ON -DFETCHCONTENT_SOURCE_DIR_FBTHRIFT=$HOME/fbthrift -DCMAKE_EXE_LINKER_FLAGS=-Wl,--strip-debug
   cmake --build _build -j "$(nproc)"
   sudo cmake --install _build
   ```

You can now [create an EdenFS checkout](/docs/edenfs/intro.md#check-out-a-git-repo).
