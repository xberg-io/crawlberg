# rubocop:disable Naming/FileName -- the publish workflow invokes the script by this name. ~keep
# frozen_string_literal: true

require 'fileutils'
require 'rbconfig'
require 'rubygems/package'
require 'stringio'
require 'zlib'

# Packages an already compiled native extension as a platform gem for one Ruby ABI.
module RubyNativePackage
  module_function

  def canonical_platform(platform)
    version = platform.version
    version = nil if platform.os == 'darwin' || (platform.os == 'linux' && version == 'gnu')
    Gem::Platform.new([platform.cpu, platform.os, version]).to_s
  end

  def validate_inputs(directory, expected_platform, version)
    validate_platform(expected_platform)
    spec = load_spec(directory, version)
    library = File.join('lib', "crawlberg_rb.#{RbConfig::CONFIG.fetch('DLEXT')}")
    validate_library(directory, library)
    [spec, library]
  end

  def validate_platform(expected_platform)
    actual = canonical_platform(Gem::Platform.local)
    return if actual == expected_platform

    raise ArgumentError, "native platform #{actual} does not match #{expected_platform}"
  end

  def load_spec(directory, version)
    spec = Gem::Specification.load(File.join(directory, 'crawlberg.gemspec'))
    raise ArgumentError, 'missing crawlberg gemspec' unless spec
    return spec if spec.name == 'crawlberg' && spec.version.to_s == version

    raise ArgumentError, "gem identity/version does not match crawlberg #{version}"
  end

  def validate_library(directory, library)
    path = File.join(directory, library)
    return if File.file?(path) && File.size(path).positive?

    raise ArgumentError, "missing or empty native extension #{library}"
  end

  def abi_requirement
    major, minor = RbConfig::CONFIG.fetch('ruby_version').split('.').map(&:to_i)
    [">= #{major}.#{minor}", "< #{major}.#{minor + 1}"]
  end

  def native_spec(spec, library, platform)
    destination = File.join('lib', 'crawlberg_rb', RbConfig::CONFIG.fetch('ruby_version'), File.basename(library))
    FileUtils.mkdir_p(File.dirname(destination))
    FileUtils.cp(library, destination)
    [platform_spec(spec, destination, platform), destination]
  end

  def platform_spec(spec, destination, platform)
    native = spec.dup
    native.platform = Gem::Platform.new(platform)
    native.extensions = []
    native.required_ruby_version = abi_requirement
    native.files = (spec.files + [destination]).uniq
    native
  end

  def verify_package(path, platform, destination, original)
    package = Gem::Package.new(path).tap(&:verify)
    verify_metadata(package.spec, platform, destination)
    return if packaged_payload(path, destination) == original

    raise ArgumentError, 'packaged native extension bytes differ'
  end

  def verify_metadata(spec, platform, destination)
    unless spec.required_ruby_version == Gem::Requirement.new(*abi_requirement)
      raise ArgumentError, 'packaged native gem has invalid Ruby ABI requirement'
    end

    return if spec.platform.to_s == platform && spec.extensions.empty? && spec.files.include?(destination)

    raise ArgumentError, 'packaged native gem has invalid platform or payload metadata'
  end

  def packaged_payload(path, destination)
    payload = nil
    Gem::Package::TarReader.new(File.open(path, 'rb')) do |outer|
      outer.each do |entry|
        payload = read_data_entry(entry, destination) if entry.full_name == 'data.tar.gz'
      end
    end

    payload
  end

  def read_data_entry(entry, destination)
    payload = nil
    Zlib::GzipReader.wrap(StringIO.new(entry.read)) do |gzip|
      Gem::Package::TarReader.new(gzip) do |inner|
        inner.each { |file| payload = file.read if file.full_name == destination }
      end
    end

    payload
  end

  def build_gem(spec, library, platform)
    original = File.binread(library)
    native, destination = native_spec(spec, library, platform)
    FileUtils.mkdir_p('pkg')
    filename = "crawlberg-#{spec.version}-#{platform}.gem"
    result = Gem::Package.build(native, false, false, File.join('pkg', filename))
    raise ArgumentError, "native gem filename does not match #{filename}" unless File.basename(result) == filename

    verify_package(File.join('pkg', filename), platform, destination, original)
    filename
  end

  def run(arguments)
    unless arguments.length == 3
      raise ArgumentError, 'usage: package-ruby-native.rb PACKAGE_DIR EXPECTED_PLATFORM VERSION'
    end

    directory, platform, version = arguments
    directory = File.expand_path(directory)
    Dir.chdir(directory) do
      spec, library = validate_inputs(directory, platform, version)
      filename = build_gem(spec, library, platform)
      puts("Verified native gem pkg/#{filename} (Ruby ABI #{RbConfig::CONFIG.fetch('ruby_version')})")
    end
  end
end

if $PROGRAM_NAME == __FILE__
  begin
    RubyNativePackage.run(ARGV)
  rescue ArgumentError => e
    warn(e.message)
    exit(1)
  end
end
# rubocop:enable Naming/FileName
