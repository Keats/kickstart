use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{Read, Write};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::str;

use glob::Pattern;
use tempfile::{TempDir, tempdir};
use walkdir::WalkDir;

use crate::definition::{Hook, TemplateDefinition};
use crate::errors::{ErrorKind, Result, map_io_err, new_error};
use crate::utils::{
    Source, build_context, create_directory, get_source, is_binary, read_file,
    render_one_off_template, write_file,
};
use crate::{Value, Variable};

/// Contains information about a given hook: what's the original path and what's the path
/// to the templated version
#[derive(Debug)]
pub struct HookFile {
    hook: Hook,
    /// Canonical path to the hook file after templating
    path: PathBuf,
}

impl HookFile {
    pub fn name(&self) -> &str {
        &self.hook.name
    }
    /// The hook original path in the template folder
    pub fn original_path(&self) -> &Path {
        &self.hook.path
    }

    /// The rendered hook canonicalized file path, this is what you want to execute.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The command that runs the hook.
    #[cfg(not(windows))]
    pub fn command(&self) -> Command {
        Command::new(&self.path)
    }

    /// The command that runs the hook. Windows ignores shebangs, so the interpreter
    /// named in the shebang line is looked up on the PATH and given the hook file.
    #[cfg(windows)]
    pub fn command(&self) -> Command {
        let content = fs::read_to_string(&self.path).unwrap_or_default();
        let shebang = content.lines().next().and_then(|line| line.strip_prefix("#!"));
        let mut words: Vec<&str> = shebang.unwrap_or_default().split_whitespace().collect();
        if words.first().and_then(|w| w.rsplit('/').next()) == Some("env") {
            words.remove(0);
        }
        let Some((interpreter, args)) = words.split_first() else {
            return Command::new(&self.path);
        };
        let mut command = Command::new(interpreter.rsplit('/').next().unwrap());
        command.args(args).arg(&self.path);
        command
    }
}

/// The current template being generated.
/// This is what you will end up interacting the most as a library.
#[derive(Debug)]
pub struct Template {
    /// The parsed template definition
    pub definition: TemplateDefinition,
    /// The variables set by the user, either interactively or through the library
    variables: HashMap<String, Value>,
    /// Local path to the template folder
    path: PathBuf,
    /// Temp dir created to store the hooks after templating
    tmp_dir: TempDir,
    /// Temp dir holding the cloned repository, if loaded from git
    clone_dir: Option<TempDir>,
}

impl Template {
    /// Load a template from a string.
    /// It will try to detect whether this is a local folder or whether
    /// it should try to clone it.
    pub fn from_input(input: &str, directory: Option<&str>) -> Result<Template> {
        match get_source(input) {
            Source::Git(remote) => Template::from_git(&remote, directory),
            Source::Local(path) => Template::from_local(&path, directory),
        }
    }

    /// Load a template from git.
    /// This will clone the repository if possible in the temporary directory of the user
    pub fn from_git(remote: &str, directory: Option<&str>) -> Result<Template> {
        // Clone into a fresh temp dir. Building the path from the remote name could point at an
        // existing folder, or the temp dir itself with a trailing slash, which we then deleted.
        let clone_dir = tempdir()?;
        let tmp = clone_dir.path();

        // Use git command rather than git2 as it seems there are some issues building it
        // on some platforms:
        // https://www.reddit.com/r/rust/comments/92mbk5/kickstart_a_scaffolding_tool_to_get_new_projects/e3ahegw
        Command::new("git")
            .args([
                "clone",
                "--depth=1",
                "--recurse-submodules",
                "--shallow-submodules",
                remote,
                &format!("{}", tmp.display()),
            ])
            .output()
            .map_err(|err| new_error(ErrorKind::Git { err }))?;
        let mut template = Template::from_local(tmp, directory)?;
        template.clone_dir = Some(clone_dir);
        Ok(template)
    }

    /// Load a template from a local path
    pub fn from_local(path: &Path, directory: Option<&str>) -> Result<Template> {
        let mut buf = path.to_path_buf();
        if let Some(dir) = directory {
            buf.push(dir);
        }
        let conf_path = buf.join("template.toml");
        if !conf_path.exists() {
            return Err(new_error(ErrorKind::MissingTemplateDefinition));
        }

        let definition: TemplateDefinition = toml::from_str(&read_file(&conf_path)?)
            .map_err(|err| new_error(ErrorKind::Toml { err }))?;

        Ok(Template {
            path: buf,
            definition,
            variables: HashMap::new(),
            tmp_dir: tempdir()?,
            clone_dir: None,
        })
    }

    pub(crate) fn get_variable_by_name(&self, name: &str) -> Result<&Variable> {
        if let Some(var) = self.definition.variables.iter().find(|v| v.name == name) {
            Ok(var)
        } else {
            Err(new_error(ErrorKind::InvalidVariableName(name.to_string())))
        }
    }

    /// Use this to get the default of the given variable.
    /// You have to pass a hashmap of previous values set because some default variables
    /// can use previous variables.
    /// Will error if the template doesn't know that variable name.
    pub fn get_default_for(&self, name: &str, vals: &HashMap<String, Value>) -> Result<Value> {
        let var = self.get_variable_by_name(name)?;
        match &var.default {
            Value::Integer(i) => Ok(Value::Integer(*i)),
            Value::Boolean(i) => Ok(Value::Boolean(*i)),
            Value::String(i) => {
                let context = build_context(vals)?;
                let rendered_default = render_one_off_template(i, &context, None)?;
                Ok(Value::String(rendered_default))
            }
        }
    }

    /// Insert a single variable.
    /// Will error if the template doesn't know that variable name.
    pub fn insert_variable(&mut self, name: &str, value: Value) -> Result<()> {
        self.get_variable_by_name(name)?;
        self.variables.insert(name.to_string(), value);

        Ok(())
    }

    /// Overwrites the variables for the template
    /// Will error if the template doesn't know one of the variables name.
    pub fn set_variables(&mut self, variables: HashMap<String, Value>) -> Result<()> {
        self.variables.clear();
        for (name, val) in variables {
            self.insert_variable(&name, val)?;
        }
        Ok(())
    }

    fn get_hooks(&self, hooks: &[Hook]) -> Result<Vec<HookFile>> {
        let context = build_context(&self.variables)?;

        let mut hooks_files = Vec::new();

        for hook in hooks {
            // First we check whether we need to run it or not
            if let Some(cond) = &hook.only_if {
                if let Some(val) = self.variables.get(&cond.name) {
                    if *val != cond.value {
                        continue;
                    }
                } else {
                    // Not having it means we didn't even ask the question
                    continue;
                }
            }

            // Then we will read the content of the file and run it through Tera
            let content = read_file(&self.path.join(&hook.path))?;
            let rendered = render_one_off_template(&content, &context, Some(hook.path.clone()))?;

            // Then we save it in a temporary file
            let out_hook_path =
                self.tmp_dir.path().join(hook.path.file_name().expect("to have a filename"));
            let mut file = File::create(&out_hook_path)?;
            write!(file, "{}", rendered)?;
            // TODO: how to make it work for windows
            #[cfg(unix)]
            {
                fs::set_permissions(&out_hook_path, fs::Permissions::from_mode(0o755))?;
            }
            hooks_files.push(HookFile { path: out_hook_path, hook: hook.clone() });
        }

        Ok(hooks_files)
    }

    /// Returns the paths of the hooks that need to be ran in the pre-gen step.
    /// The path will point to a temporary file and not the path of the template as it will
    /// be templated.
    pub fn get_pre_gen_hooks(&self) -> Result<Vec<HookFile>> {
        self.get_hooks(&self.definition.pre_gen_hooks)
    }

    /// Returns the paths of the hooks that need to be ran in the post-gen step.
    /// The path will point to a temporary file and not the path of the template as it will
    /// be templated.
    pub fn get_post_gen_hooks(&self) -> Result<Vec<HookFile>> {
        self.get_hooks(&self.definition.post_gen_hooks)
    }

    /// Checks whether the variable should be asked at all.
    /// This will evaluate whatever condition if it has one.
    /// Use that rather than accessing the variable.default as the value might be templated.
    /// Will error if the template doesn't know that variable name.
    pub fn should_ask_variable(&self, name: &str, vals: &HashMap<String, Value>) -> Result<bool> {
        let var = self.get_variable_by_name(name)?;
        if let Some(ref cond) = var.only_if {
            if let Some(val) = vals.get(&cond.name) {
                Ok(val == &cond.value)
            } else {
                // This means we never even asked the question
                Ok(false)
            }
        } else {
            Ok(true)
        }
    }

    /// Generate the template at the given output directory
    pub fn generate(&self, output_dir: &Path) -> Result<()> {
        let context = build_context(&self.variables)?;

        if !output_dir.exists() {
            create_directory(output_dir)?;
        }
        let output_dir = output_dir.canonicalize()?;

        // Create the glob patterns of files to copy without rendering first, only once
        let mut patterns = Vec::with_capacity(self.definition.copy_without_render.len());
        for s in &self.definition.copy_without_render {
            let rendered = render_one_off_template(s, &context, None)?;
            match Pattern::new(&rendered) {
                Ok(p) => patterns.push(p),
                Err(err) => {
                    return Err(new_error(ErrorKind::InvalidGlobPattern {
                        err,
                        pattern_before_rendering: s.clone(),
                        pattern_after_rendering: if s == &rendered { None } else { Some(rendered) },
                    }));
                }
            };
        }

        let start_path = if let Some(ref directory) = self.definition.directory {
            self.path.join(directory)
        } else {
            self.path.clone()
        };

        // determine if output_dir is a subdirectory of the template itself. this is used in the
        // exclusion below; ensuring that if the output dir is **not** a subdirectory of the
        // template (i.e. the template is a subdirectory of the output dir, as in a monorepo)
        let start_path_canon = map_io_err(start_path.canonicalize(), &start_path)?;
        let output_dir_is_inside_template = output_dir.starts_with(&start_path_canon);

        // And now generate the files in the output dir given
        let walker = WalkDir::new(&start_path)
            .follow_links(self.definition.follow_symlinks)
            .into_iter()
            .filter_entry(|e| {
                // Ignore .git/ folder
                let relative_path = e.path().strip_prefix(&start_path).expect("Stripping prefix");
                if relative_path.starts_with(".git/")
                    || (relative_path.is_dir() && relative_path.starts_with(".git"))
                    || {
                        let canon = e.path().canonicalize().expect("to canonicalize");
                        canon.starts_with(&output_dir)
                            && (output_dir_is_inside_template
                                || !canon.starts_with(&start_path_canon))
                    }
                {
                    return false;
                }
                true
            })
            .filter_map(|e| e.ok());

        let hooks_paths = self.definition.all_hooks_paths();

        'outer: for entry in walker {
            // Skip root folder and the template.toml
            if entry.path() == self.path || entry.path() == self.path.join("template.toml") {
                continue;
            }

            let path = entry.path().strip_prefix(&self.path).unwrap();
            if path.starts_with(&output_dir) {
                continue;
            }
            let path_str = format!("{}", path.display());
            for ignored in &self.definition.ignore {
                if ignored == &path_str || path_str.starts_with(ignored) {
                    continue 'outer;
                }
            }

            // We automatically ignore hooks file
            if hooks_paths.contains(&path_str) {
                continue 'outer;
            }

            let path_str = path_str.replace("$$", "|");
            let tpl = render_one_off_template(&path_str, &context, None)?;
            let real_path = output_dir.join(Path::new(&tpl));

            if entry.path().is_dir() {
                create_directory(&real_path)?;
                continue;
            }

            // For patterns, we do not want the output directory to be included
            let glob_real_path = real_path.strip_prefix(&output_dir).expect("valid path");
            if patterns.iter().any(|p| p.matches_path(glob_real_path)) {
                map_io_err(fs::copy(entry.path(), &real_path), entry.path())?;
                continue;
            }

            // Only pass non-binary files through Tera
            let mut f = File::open(entry.path())?;
            let mut buffer = Vec::new();
            f.read_to_end(&mut buffer)?;

            if is_binary(&buffer) {
                map_io_err(fs::copy(entry.path(), &real_path), entry.path())?;
                continue;
            }

            let contents = render_one_off_template(
                str::from_utf8(&buffer).unwrap(),
                &context,
                Some(entry.path().to_path_buf()),
            )?;

            write_file(&real_path, &contents)?;
        }

        for cleanup in &self.definition.cleanup {
            if let Some(val) = self.variables.get(&cleanup.name)
                && *val == cleanup.value
            {
                for p in &cleanup.paths {
                    let actual_path = render_one_off_template(p, &context, None)?;
                    let path_to_delete = output_dir.join(actual_path).canonicalize()?;
                    // Avoid path traversals
                    if !path_to_delete.starts_with(&output_dir) || !path_to_delete.exists() {
                        continue;
                    }
                    if path_to_delete.is_dir() {
                        map_io_err(fs::remove_dir_all(&path_to_delete), &path_to_delete)?;
                    } else {
                        map_io_err(fs::remove_file(&path_to_delete), &path_to_delete)?;
                    }
                }
            }
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;

    #[test]
    fn can_generate_from_local_path() {
        let dir = tempdir().unwrap();
        let mut tpl = Template::from_input("examples/complex", None).unwrap();
        tpl.set_variables(tpl.definition.default_values().unwrap()).unwrap();
        tpl.generate(dir.path()).unwrap();
        assert!(!dir.path().join("some-project").join("template.toml").exists());
        assert!(dir.path().join("some-project").join("logo.png").exists());
    }

    #[test]
    fn can_generate_from_local_path_with_directory() {
        let dir = tempdir().unwrap();
        let mut tpl = Template::from_input("examples/with-directory", None).unwrap();
        tpl.set_variables(tpl.definition.default_values().unwrap()).unwrap();
        tpl.generate(dir.path()).unwrap();
        assert!(dir.path().join("template_root").join("Howdy.py").exists());
    }

    #[test]
    fn can_generate_from_local_path_with_directory_param() {
        let dir = tempdir().unwrap();
        let mut tpl = Template::from_input("./", Some("examples/complex")).unwrap();
        tpl.set_variables(tpl.definition.default_values().unwrap()).unwrap();
        tpl.generate(dir.path()).unwrap();
        assert!(!dir.path().join("some-project").join("template.toml").exists());
        assert!(dir.path().join("some-project").join("logo.png").exists());
    }

    #[test]
    fn can_generate_from_remote_repo() {
        let dir = tempdir().unwrap();
        let mut tpl =
            Template::from_input("https://github.com/Keats/rust-cli-template", None).unwrap();
        tpl.set_variables(tpl.definition.default_values().unwrap()).unwrap();
        tpl.generate(dir.path()).unwrap();
        assert!(!dir.path().join("My-CLI").join("template.toml").exists());
        assert!(dir.path().join("My-CLI").join(".travis.yml").exists());
    }

    #[test]
    fn can_generate_from_remote_repo_with_directory() {
        let dir = tempdir().unwrap();
        let mut tpl =
            Template::from_input("https://github.com/Keats/kickstart", Some("examples/complex"))
                .unwrap();
        tpl.set_variables(tpl.definition.default_values().unwrap()).unwrap();
        tpl.generate(dir.path()).unwrap();
        assert!(!dir.path().join("some-project").join("template.toml").exists());
        assert!(dir.path().join("some-project").join("logo.png").exists());
    }

    #[test]
    fn cloning_does_not_delete_existing_temp_folder() {
        // The repo lives directly in the temp dir, which is where the old code used to clone
        let repo = tempfile::Builder::new().prefix("kickstart-test").tempdir().unwrap();
        fs::copy("examples/super-basic/template.toml", repo.path().join("template.toml")).unwrap();
        let git = |args: &[&str]| {
            let status = Command::new("git")
                .args(["-c", "user.name=test", "-c", "user.email=test@test"])
                .args(args)
                .current_dir(repo.path())
                .status()
                .unwrap();
            assert!(status.success());
        };
        git(&["init", "-q"]);
        git(&["add", "."]);
        git(&["commit", "-q", "-m", "init"]);

        let tpl = Template::from_git(&format!("{}", repo.path().display()), None).unwrap();
        assert!(repo.path().join("template.toml").exists());
        assert_ne!(tpl.path, repo.path());
    }

    #[test]
    fn can_generate_handling_slug() {
        let dir = tempdir().unwrap();
        let mut tpl = Template::from_input("examples/slugify", None).unwrap();
        tpl.set_variables(tpl.definition.default_values().unwrap()).unwrap();
        tpl.generate(dir.path()).unwrap();
        assert!(!dir.path().join("template.toml").exists());
        assert!(dir.path().join("hello.md").exists());
    }

    #[test]
    fn can_generate_with_skipped_only_if_variables() {
        let dir = tempdir().unwrap();
        let mut tpl = Template::from_input("examples/complex", None).unwrap();
        let mut vals = tpl.definition.default_values().unwrap();
        vals.insert("database".to_string(), Value::String("mysql".to_string()));
        vals.remove("pg_version");
        tpl.set_variables(vals).unwrap();
        tpl.generate(dir.path()).unwrap();
        let readme = read_file(&dir.path().join("some-project").join("README.md")).unwrap();
        assert!(readme.contains("The project uses mysql"));
        assert!(!readme.contains("10.4"));
    }

    // https://github.com/Keats/kickstart/pull/86
    #[test]
    fn can_generate_nested_template_in_output_dir() {
        let dir = tempdir().unwrap();
        let tpl_dir = dir.path().join("templates").join("basic");
        fs::create_dir_all(tpl_dir.join("{{directory_name}}")).unwrap();
        fs::write(
            tpl_dir.join("template.toml"),
            r#"
name = "Basic"
description = "A basic template"
kickstart_version = 1

[[variables]]
name = "directory_name"
default = "Hello"
prompt = "Directory name?"
"#,
        )
        .unwrap();
        fs::write(tpl_dir.join("{{directory_name}}").join("hey.txt"), "hey").unwrap();

        let mut tpl = Template::from_input(tpl_dir.to_str().unwrap(), None).unwrap();
        tpl.set_variables(tpl.definition.default_values().unwrap()).unwrap();
        tpl.generate(dir.path()).unwrap();
        assert!(dir.path().join("Hello").join("hey.txt").exists());
    }

    // https://github.com/Keats/kickstart/pull/86
    // Same as test above but with a symlink pointing to the dir
    #[test]
    #[cfg(unix)]
    fn nested_template_symlink_to_output_dir_does_not_recurse() {
        let dir = tempdir().unwrap();
        let tpl_dir = dir.path().join("templates").join("basic");
        fs::create_dir_all(tpl_dir.join("{{directory_name}}")).unwrap();
        fs::write(
            tpl_dir.join("template.toml"),
            r#"
name = "Basic"
description = "A basic template"
kickstart_version = 1
follow_symlinks = true

[[variables]]
name = "directory_name"
default = "Hello"
prompt = "Directory name?"
"#,
        )
        .unwrap();
        fs::write(tpl_dir.join("{{directory_name}}").join("hey.txt"), "hey").unwrap();
        fs::write(dir.path().join("other.txt"), "other").unwrap();
        std::os::unix::fs::symlink("../..", tpl_dir.join("link_to_root")).unwrap();

        let mut tpl = Template::from_input(tpl_dir.to_str().unwrap(), None).unwrap();
        tpl.set_variables(tpl.definition.default_values().unwrap()).unwrap();
        tpl.generate(dir.path()).unwrap();
        assert!(dir.path().join("Hello").join("hey.txt").exists());
        assert!(!dir.path().join("link_to_root").exists());
    }
}
