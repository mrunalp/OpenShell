# SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
# SPDX-License-Identifier: Apache-2.0

{
  pkgs,
  toolchains,
  rustToolchain,
  qemuPkgs ? pkgs,
  firmwarePkgs ? pkgs,
}:

let
  isAarch64 = pkgs.stdenv.hostPlatform.isAarch64;
  gnuTarget = toolchains.${if isAarch64 then "aarch64-gnu" else "x86_64-gnu"}.target;
  muslTarget = toolchains.${if isAarch64 then "aarch64-musl" else "x86_64-musl"}.target;
  images = import ./images.nix {
    inherit pkgs qemuPkgs firmwarePkgs;
  };
  tmachine = pkgs.callPackage ./. {
    OVMF = firmwarePkgs.OVMF;
  };
  testRunnerUnwrapped = pkgs.callPackage ../runner {
    OVMF = firmwarePkgs.OVMF;
  };
  qemu = qemuPkgs.qemu.override { hostCpuOnly = true; };
  nextestVersion =
    let
      version = "0.9.143";
    in
    assert pkgs.lib.assertMsg (
      pkgs.cargo-nextest.version == version
    ) "the guest cargo-nextest (${version}) must match the host's (${pkgs.cargo-nextest.version})";
    version;
  # Release assets for the guest, whose architecture matches the host's.
  guestArch = if isAarch64 then "aarch64" else "x86_64";
  nextestAsset =
    {
      aarch64 = {
        name = "cargo-nextest-${nextestVersion}-aarch64-unknown-linux-musl.tar.gz";
        sha256 = "0560ce0ce017f368c54b5db86588370fc03b470985490fa81200e62a657dda05";
      };
      x86_64 = {
        name = "cargo-nextest-${nextestVersion}-x86_64-unknown-linux-musl.tar.gz";
        sha256 = "6d891c18105ec2d33f6e441a4f92b7ccab47ba263e22055c8bb66884243f3389";
      };
    }
    .${guestArch};
  setupInputs = {
    cargo_nextest_archive = "${pkgs.fetchurl {
      url = "https://github.com/nextest-rs/nextest/releases/download/cargo-nextest-${nextestVersion}/${nextestAsset.name}";
      inherit (nextestAsset) sha256;
    }}";
  };
  k3sVersion = "1.33.13+k3s2";
  k3sRelease = "https://github.com/k3s-io/k3s/releases/download/v${pkgs.lib.escapeURL k3sVersion}";
  k3sAsset =
    {
      aarch64 = {
        name = "k3s-arm64";
        sha256 = "cf6afb3944f9ecf120fa2837b542479018c08f9ea1d1d181d4a68445e7717a8d";
      };
      x86_64 = {
        name = "k3s";
        sha256 = "1572f0f23bd5a844bd405b71875877aacacc7ab79e279d3d73735654c37c7735";
      };
    }
    .${guestArch};
  k3sSetupInputs = {
    k3s_binary = "${pkgs.fetchurl {
      url = "${k3sRelease}/${k3sAsset.name}";
      inherit (k3sAsset) sha256;
    }}";
    # The install script from the same release tag (get.k3s.io serves the latest).
    k3s_installer = "${pkgs.fetchurl {
      url = "https://raw.githubusercontent.com/k3s-io/k3s/v${pkgs.lib.escapeURL k3sVersion}/install.sh";
      sha256 = "9ca7930c31179d83bc13de20078fd8ad3e1ee00875b31f39a7e524ca4ef7d9de";
    }}";
    # What k3s installers deploy besides OpenShell, staged in the cached setup
    # layer with the images it uses (ansible/playbooks/k3s.yaml).
    agent_sandbox_manifest = "${pkgs.fetchurl {
      url = "https://github.com/kubernetes-sigs/agent-sandbox/releases/download/v0.5.0/manifest.yaml";
      sha256 = "ccfe3649de8b33f0ee0ec635e2c7b40e1c468ad9fde6aac7c7379501327d9c4c";
    }}";
    openbao_chart = "${pkgs.fetchurl {
      url = "https://github.com/openbao/openbao-helm/releases/download/openbao-0.28.3/openbao-0.28.3.tgz";
      sha256 = "8612ab52ca1383b61dbf54c0a40691aaeba2bb9f4e542134c9ad06fce15a907c";
    }}";
    openbao_fixture_values = "../support/kube/fixtures/openbao-values.yaml";
    postgres_fixture = "../support/kube/fixtures/postgres.yaml";
  };
  # The setup of an environment built on `parent`: its playbooks and inputs,
  # then `extra`'s. A parent with a compute driver also passes it as
  # `environment_driver`, for setup that configures the gateway's driver table.
  setupOf = parent: extra: {
    inherit (parent) use_galaxy;
    playbooks = parent.playbooks ++ (extra.playbooks or [ ]);
    inputs =
      setupInputs
      // (parent.inputs or { })
      // (if parent ? driver then { environment_driver = parent.driver; } else { })
      // (extra.inputs or { });
  };
  # Every installer loads the sandbox workload image tests run python3 in.
  e2ePythonImage = "../../artifacts/images/openshell-e2e-python-dev.tar";
  k3sInputs = {
    openshell_cli_binary = "../../artifacts/binaries/${muslTarget}/openshell";
    openshell_e2e_python_image = e2ePythonImage;
    openshell_gateway_image = "../../artifacts/images/openshell-gateway-tmachine.tar";
    openshell_helm_chart = "../../artifacts/helm/openshell-0.0.0.tgz";
    openshell_sandbox_image = "../../artifacts/images/openshell-sandbox-tmachine.tar";
    openshell_supervisor_image = "../../artifacts/images/openshell-supervisor-tmachine.tar";
  };
  # An installer that deploys OpenShell on k3s with the Helm chart
  # (ansible/playbooks/openshell-k3s.yaml). Each `fixtures` entry names a
  # playbook, ansible/playbooks/k3s-<fixture>.yaml, that stages something the
  # gateway depends on first. `values` are Helm values files applied in order
  # after the base values, `tls` serves the gateway over mTLS, and `testEnv`
  # is published to tests. Each installer is one disk layer, so installers
  # share playbooks, not work.
  k3sInstaller =
    {
      name,
      fixtures ? [ ],
      values ? [ ],
      tls ? false,
      testEnv ? { },
      inputs ? { },
    }:
    {
      inherit name;
      use_galaxy = false;
      playbooks = map (fixture: "ansible/playbooks/k3s-${fixture}.yaml") fixtures ++ [
        "ansible/playbooks/openshell-k3s.yaml"
      ];
      inputs =
        k3sInputs
        // inputs
        // pkgs.lib.optionalAttrs tls { openshell_k3s_tls = "true"; }
        // builtins.listToAttrs (
          pkgs.lib.imap0 (index: file: {
            name = "openshell_k3s_values_${pkgs.lib.fixedWidthNumber 2 index}";
            value = file;
          }) values
        )
        // pkgs.lib.mapAttrs' (
          name: pkgs.lib.nameValuePair "openshell_k3s_test_env_${name}"
        ) testEnv;
    };
  chartValues = file: "../../deploy/helm/openshell/ci/${file}";
  fedoraPodman = podman: {
    machine = "fedora";
    driver = "podman";
    use_galaxy = false;
    playbooks = [
      "ansible/playbooks/nextest.yaml"
      "ansible/playbooks/test-tools.yaml"
      "ansible/playbooks/selinux.yaml"
      "ansible/playbooks/podman-${podman}.yaml"
    ];
  };
  # Base environments, keyed by name: a machine and the playbooks that set up
  # its container engine (or k3s), with the inputs they read.
  bases = {
    ubuntu-docker-rootful = {
      machine = "ubuntu";
      driver = "docker";
      use_galaxy = true;
      playbooks = [
        "ansible/playbooks/disable-unattended-upgrades.yaml"
        "ansible/playbooks/nextest.yaml"
        "ansible/playbooks/test-tools.yaml"
        "ansible/playbooks/docker.yaml"
      ];
    };
    ubuntu-k3s = {
      machine = "ubuntu";
      use_galaxy = false;
      playbooks = [
        "ansible/playbooks/disable-unattended-upgrades.yaml"
        "ansible/playbooks/nextest.yaml"
        "ansible/playbooks/test-tools.yaml"
        "ansible/playbooks/k3s.yaml"
      ];
      inputs = k3sSetupInputs;
    };
    fedora-podman-rootful = fedoraPodman "rootful";
    fedora-podman-rootless = fedoraPodman "rootless";
  };
  dockerBases = [ "ubuntu-docker-rootful" ];
  podmanBases = [
    "fedora-podman-rootful"
    "fedora-podman-rootless"
  ];
  # An environment named <base>-<suffix>: a base with more setup playbooks and
  # the inputs they read, run after the base's own.
  withSetup =
    base: suffix: setup:
    let
      parent = bases.${base};
    in
    {
      name = "${base}-${suffix}";
      inherit (parent) machine;
      setup = setupOf parent setup;
    };
  # Feature environments, <base>-<feature>, one per base the feature supports.
  # A suite that needs a feature's setup runs in that environment, so the setup
  # lands in a cached layer and other suites don't carry it. Each feature is a
  # file, features/<feature>.nix, that takes the base lists and the musl
  # target and returns the bases it supports and its setup.
  featureFiles = pkgs.lib.filterAttrs (
    file: type: type == "regular" && pkgs.lib.hasSuffix ".nix" file
  ) (builtins.readDir ./features);
  features = pkgs.lib.mapAttrs' (
    file: _:
    pkgs.lib.nameValuePair (pkgs.lib.removeSuffix ".nix" file) (
      import (./features + "/${file}") { inherit dockerBases podmanBases muslTarget; }
    )
  ) featureFiles;
  featureEnvironments = pkgs.lib.concatMap (
    feature: map (base: withSetup base feature features.${feature}.setup) features.${feature}.bases
  ) (builtins.attrNames features);
  # <podman base>-userns-{default,auto,keep-id,private} configure the Podman
  # gateway's user-namespace mode, for the Podman driver suite. Every installer
  # applies the mode through /etc/openshell-test/gateway-overrides.toml. They
  # also configure an additional destination CA, whose delivery the Podman
  # driver suite in ai-openshell/desktop checks in each mode.
  podmanUsernsEnvironments = pkgs.lib.concatMap (
    base:
    map (
      userns:
      withSetup base "userns-${userns}" {
        playbooks = [
          "ansible/playbooks/drivers/podman/userns.yaml"
          "ansible/playbooks/additional-ca.yaml"
        ];
        inputs.podman_userns_mode = userns;
      }
    ) podmanUsernsModes
  ) podmanBases;
  podmanUsernsModes = [
    "default"
    "auto"
    "keep-id"
    "private"
  ];
  config = (pkgs.formats.yaml { }).generate "tmachine-config.yaml" {
    machines = [
      {
        name = "ubuntu";
        base_image = "${images.ubuntu}";
      }
      {
        name = "fedora";
        base_image = "${images.fedora}";
      }
    ];

    environments =
      pkgs.lib.mapAttrsToList (name: base: {
        inherit name;
        inherit (base) machine;
        setup = setupOf base { };
      }) bases
      ++ featureEnvironments
      ++ podmanUsernsEnvironments;

    installers = [
      (k3sInstaller { name = "k3s"; })
      (k3sInstaller {
        name = "k3s-ha";
        fixtures = [ "postgres" ];
        values = [ "ansible/playbooks/files/k3s-values-ha.yaml" ];
        tls = true;
      })
      (k3sInstaller {
        name = "k3s-workspace-managed";
        fixtures = [ "regcred" ];
        values = [
          (chartValues "values-workspace-managed.yaml")
          (chartValues "values-credential-driver-kubernetes-secrets.yaml")
        ];
        # The supervisor reads the client certificate only with TLS on.
        tls = true;
        testEnv.OPENSHELL_TEST_KUBE_IMAGE_PULL_SECRET = "e2e-regcred";
      })
      (k3sInstaller {
        name = "k3s-workspace-operator";
        fixtures = [ "workspace-chart" ];
        values = [ (chartValues "values-workspace-operator.yaml") ];
        inputs.openshell_workspace_helm_chart = "../../artifacts/helm/openshell-workspace-0.0.0.tgz";
      })
      (k3sInstaller {
        name = "k3s-credentials-secrets";
        values = [ (chartValues "values-credential-driver-kubernetes-secrets.yaml") ];
        testEnv.OPENSHELL_TEST_CREDENTIAL_DRIVER = "kubernetes-secrets";
      })
      (k3sInstaller {
        name = "k3s-credentials-vault";
        fixtures = [ "openbao" ];
        values = [ (chartValues "values-credential-driver-vault.yaml") ];
        testEnv.OPENSHELL_TEST_CREDENTIAL_DRIVER = "vault";
      })
      {
        name = "none";
        use_galaxy = false;
        playbooks = [ ];
        inputs = { };
      }
      {
        name = "binaries";
        use_galaxy = false;
        playbooks = [
          "ansible/playbooks/openshell.yaml"
          "ansible/playbooks/gateway.yaml"
        ];
        inputs = {
          openshell_cli_binary = "../../artifacts/binaries/${muslTarget}/openshell";
          openshell_gateway_binary = "../../artifacts/binaries/${gnuTarget}/openshell-gateway";
          openshell_e2e_python_image = e2ePythonImage;
          openshell_supervisor_image = "../../artifacts/images/openshell-supervisor-tmachine.tar";
          openshell_sandbox_image = "../../artifacts/images/openshell-sandbox-tmachine.tar";
        };
      }
      {
        name = "deb";
        use_galaxy = false;
        playbooks = [
          "ansible/playbooks/openshell-deb.yaml"
        ];
        inputs = {
          openshell_deb = "../../artifacts/packages/openshell.deb";
          openshell_e2e_python_image = e2ePythonImage;
          openshell_supervisor_image = "../../artifacts/images/openshell-supervisor-tmachine.tar";
          openshell_sandbox_image = "../../artifacts/images/openshell-sandbox-tmachine.tar";
        };
      }
      {
        # The deb installer, with the Docker compute driver run as an external service,
        # built from the same revision as the gateway.
        name = "deb-external-docker-driver";
        use_galaxy = false;
        playbooks = [
          "ansible/playbooks/openshell-deb.yaml"
        ];
        inputs = {
          openshell_deb = "../../artifacts/packages/openshell.deb";
          openshell_e2e_python_image = e2ePythonImage;
          openshell_external_driver_binary = "../../artifacts/external-drivers/${gnuTarget}/openshell-driver-docker";
          openshell_external_driver_name = "external";
          openshell_supervisor_image = "../../artifacts/images/openshell-supervisor-tmachine.tar";
          openshell_sandbox_image = "../../artifacts/images/openshell-sandbox-tmachine.tar";
        };
      }
      {
        # Installs the latest published release, as the baseline of an upgrade
        # test, and stages the candidate under /var/lib/openshell-qualification
        # for the `upgrade` disruption to install.
        name = "deb-upgrade-source";
        use_galaxy = false;
        playbooks = [ "ansible/playbooks/openshell-deb-upgrade-source.yaml" ];
        inputs = {
          openshell_deb = "../../artifacts/upgrade/deb/source/openshell.deb";
          openshell_supervisor_image = "../../artifacts/upgrade/source-images/openshell-supervisor-tmachine.tar";
          openshell_sandbox_image = "../../artifacts/upgrade/source-images/openshell-sandbox-tmachine.tar";
          openshell_e2e_python_image = e2ePythonImage;
          openshell_candidate_deb = "../../artifacts/packages/openshell.deb";
          openshell_candidate_supervisor_image = "../../artifacts/images/openshell-supervisor-tmachine.tar";
          openshell_candidate_sandbox_image = "../../artifacts/images/openshell-sandbox-tmachine.tar";
        };
      }
      {
        # The deb-upgrade-source installer for the rpm packages.
        name = "rpm-upgrade-source";
        use_galaxy = false;
        playbooks = [ "ansible/playbooks/openshell-rpm-upgrade-source.yaml" ];
        inputs = {
          openshell_rpm = "../../artifacts/upgrade/rpm/source/openshell.rpm";
          openshell_gateway_rpm = "../../artifacts/upgrade/rpm/source/openshell-gateway.rpm";
          openshell_supervisor_image = "../../artifacts/upgrade/source-images/openshell-supervisor-tmachine.tar";
          openshell_sandbox_image = "../../artifacts/upgrade/source-images/openshell-sandbox-tmachine.tar";
          openshell_e2e_python_image = e2ePythonImage;
          openshell_candidate_rpm = "../../artifacts/packages/rpm/openshell.rpm";
          openshell_candidate_gateway_rpm = "../../artifacts/packages/rpm/openshell-gateway.rpm";
          openshell_candidate_supervisor_image = "../../artifacts/images/openshell-supervisor-tmachine.tar";
          openshell_candidate_sandbox_image = "../../artifacts/images/openshell-sandbox-tmachine.tar";
        };
      }
      {
        name = "rpm";
        use_galaxy = false;
        playbooks = [ "ansible/playbooks/openshell-rpm.yaml" ];
        inputs = {
          openshell_rpm = "../../artifacts/packages/rpm/openshell.rpm";
          openshell_gateway_rpm = "../../artifacts/packages/rpm/openshell-gateway.rpm";
          openshell_e2e_python_image = e2ePythonImage;
          openshell_supervisor_image = "../../artifacts/images/openshell-supervisor-tmachine.tar";
          openshell_sandbox_image = "../../artifacts/images/openshell-sandbox-tmachine.tar";
        };
      }
    ];

    testsuites = [
      {
        name = "shell";
        playbooks = [ "ansible/playbooks/shell.yaml" ];
        inputs = { };
        interactive = true;
      }
      {
        name = "e2e-podman";
        playbooks = [ "ansible/playbooks/drivers/podman/e2e.yaml" ];
        inputs = {
          openshell_podman_e2e_test_bundle = "../../artifacts/test-archives/${muslTarget}/openshell-podman-e2e-tests.tar";
          openshell_podman_e2e_workload_image = e2ePythonImage;
        };
      }
    ];
  };

  runner = pkgs.writeShellApplication {
    name = "tmachine";
    runtimeInputs = [
      qemu
      pkgs.ansible
      pkgs.git
      pkgs.sshpass
    ];
    text = ''
      root=$(git rev-parse --show-toplevel)
      cd "$root/tests/tmachine"
      export ANSIBLE_CONFIG="$PWD/ansible/ansible.cfg"
      exec ${tmachine}/bin/tmachine --config ${config} "$@"
    '';
  };

  # Runs a test family in a tmachine environment with tests/runner
  # (`nix run .#openshell-test-runner -- run --environment ubuntu-docker-rootful
  # --installer deb --family conformance`). It cross-builds guest test bundles
  # and drives tmachine sessions, so it needs the toolchains and the VM tools.
  testRunner = pkgs.writeShellApplication {
    name = "openshell-test-runner";
    runtimeInputs = [
      qemu
      pkgs.ansible
      pkgs.cargo-nextest
      pkgs.coreutils
      pkgs.git
      pkgs.sshpass
      rustToolchain
    ];
    runtimeEnv =
      pkgs.lib.foldl' (env: toolchain: env // toolchain.env) { } (builtins.attrValues toolchains)
      // {
        TMACHINE_CONFIG = "${config}";
      };
    text = ''
      root=$(git rev-parse --show-toplevel)
      export ANSIBLE_CONFIG="$root/tests/tmachine/ansible/ansible.cfg"
      exec ${testRunnerUnwrapped}/bin/openshell-test-runner "$@"
    '';
  };
in
{
  package = runner;
  unwrapped = tmachine;
  inherit config testRunner testRunnerUnwrapped;
}
