# OceanBase seekdb Development Guide

## About this guide

* **The target audience** of this guide is [OceanBase seekdb](https://www.seekdb.ai/) contributors, both new and experienced.
* **The objective** of this guide is to help contributors become an expert of OceanBase seekdb, who is familiar with its design and implementation and thus is able to use it fluently in the real world as well as develop OceanBase seekdb itself deeply.

## The structure of this guide

At present, the guide is composed of the following parts:

### 1. Get Started

This section helps you set up the development environment and get OceanBase seekdb running on your machine. Follow these steps in order if you're new to the project.

1. [Get the code, build and run](build-and-run.md) - Clone the repository, build the project, and connect to the seekdb server
2. [Build for Android](android.md) - Cross-compile and run seekdb on an Android arm64-v8a device
3. [Build for iOS](ios.md) - Cross-compile seekdb into SeekDB.framework for iOS devices and simulators
4. [Build for WebAssembly](webassembly.md) - Compile seekdb with Emscripten into a WebAssembly engine and browser SQL shell
5. [Homebrew optimization](homebrew.md) - Configure mirrors when Homebrew downloads are slow

### 2. SQL behavior

These documents define the supported forms and limits of individual SQL features:

1. [PL/pgSQL functions in expression indexes](plpgsql-expression-indexes.md) - Eligible functions, remaining restrictions and the effect of replacing a function

### 3. Contribute to OceanBase seekdb

Ready to contribute? This guide will help you get involved in the OceanBase community:

1. [Commit code and submit a pull request](contributing.md) - Step-by-step guide to contributing code changes

---

**Note**: If you're new to the project, we recommend following the sections in order. Experienced contributors can jump directly to the sections they need.
