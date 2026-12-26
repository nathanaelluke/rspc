use crate::ui::dirstack::{DirStack, DirStackItem, Path, ScrollingState};

/// Iterator over the files at and below an item of a [`DirStack`].
pub struct Walk<'a, T, S>
where
    T: std::fmt::Debug + DirStackItem + Clone + Send,
    S: ScrollingState + std::fmt::Debug + Default,
{
    stack: &'a DirStack<T, S>,
    file: Option<&'a T>,
    /// The directories being listed, from the outermost to the innermost.
    dirs: Vec<(Path, std::slice::Iter<'a, T>)>,
}

impl<T, S> DirStack<T, S>
where
    T: std::fmt::Debug + DirStackItem + Clone + Send,
    S: ScrollingState + std::fmt::Debug + Default,
{
    /// Lists the files at and below `item`, which has to be in the current
    /// directory. Directories that are not loaded yet are left out.
    pub fn walk<'a>(&'a self, item: &'a T) -> Walk<'a, T, S> {
        let mut walk = Walk {
            stack: self,
            file: None,
            dirs: Vec::new(),
        };
        if item.is_file() {
            walk.file = Some(item);
        } else {
            walk.enter(self.path().join(item.as_path()));
        }
        walk
    }
}

impl<T, S> Walk<'_, T, S>
where
    T: std::fmt::Debug + DirStackItem + Clone + Send,
    S: ScrollingState + std::fmt::Debug + Default,
{
    fn enter(&mut self, path: Path) {
        if let Some(dir) = self.stack.get(&path) {
            self.dirs.push((path, dir.items.iter()));
        }
    }
}

impl<'a, T, S> Iterator for Walk<'a, T, S>
where
    T: std::fmt::Debug + DirStackItem + Clone + Send,
    S: ScrollingState + std::fmt::Debug + Default,
{
    type Item = &'a T;

    fn next(&mut self) -> Option<Self::Item> {
        if let Some(file) = self.file.take() {
            return Some(file);
        }
        loop {
            let (path, items) = self.dirs.last_mut()?;
            match items.next() {
                Some(item) if item.is_file() => return Some(item),
                Some(item) => {
                    let subdir = path.join(item.as_path());
                    self.enter(subdir);
                }
                None => {
                    self.dirs.pop();
                }
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod test {
    use itertools::Itertools;

    use crate::{
        mpd::commands::Song,
        ui::{
            dir_or_song::DirOrSong,
            dirstack::{DirStack, DirStackItem, ListState},
        },
    };

    fn song(name: &str) -> DirOrSong {
        DirOrSong::Song(Song {
            file: name.to_owned(),
            ..Default::default()
        })
    }

    fn walk_all(stack: &DirStack<DirOrSong, ListState>) -> Vec<&DirOrSong> {
        let items = &stack.current().items;
        items.iter().flat_map(|item| stack.walk(item)).collect()
    }

    #[test]
    fn many_dirs_without_songs_do_not_overflow_the_stack() {
        let mut stack = DirStack::new(vec![DirOrSong::name_only("all".to_owned())]);
        let mut items = vec![DirOrSong::name_only("empty".to_owned()); 100_000];
        items.push(song("last"));
        stack.insert(["all"].into(), items);

        assert_eq!(walk_all(&stack), vec![&song("last")]);
    }

    #[test]
    fn songs_in_subdirs_are_listed() {
        let mut stack = DirStack::<DirOrSong, ListState>::new(vec![
            DirOrSong::name_only("dirA".to_owned()),
            DirOrSong::name_only("dirB".to_owned()),
            song("song1"),
            DirOrSong::name_only("dirC".to_owned()),
            song("song2"),
            DirOrSong::name_only("dirD".to_owned()),
            song("song3"),
            song("song4"),
        ]);

        stack.insert(["dirA"].into(), vec![song("songA1"), song("songA2")]);
        stack.insert(
            ["dirB"].into(),
            vec![DirOrSong::name_only("dirB1".to_owned())],
        );
        stack.insert(
            ["dirB", "dirB1"].into(),
            vec![song("songB1a"), song("songB1b")],
        );
        stack.insert(["dirC"].into(), vec![]);
        stack.insert(["dirD"].into(), vec![song("songD1")]);

        let result = walk_all(&stack);

        assert_eq!(
            result,
            vec![
                &song("songA1"),
                &song("songA2"),
                &song("songB1a"),
                &song("songB1b"),
                &song("song1"),
                &song("song2"),
                &song("songD1"),
                &song("song3"),
                &song("song4"),
            ],
        );
    }

    #[test]
    fn walk_nonexistent_dir_yields_no_songs() {
        let stack = DirStack::<DirOrSong, ListState>::new(vec![
            DirOrSong::name_only("dirA".to_owned()),
            DirOrSong::name_only("dirB".to_owned()),
            song("song1"),
            DirOrSong::name_only("dirC".to_owned()),
            song("song2"),
            DirOrSong::name_only("dirD".to_owned()),
            song("song3"),
            song("song4"),
        ]);

        let result = stack
            .walk(&DirOrSong::name_only("nonexistent".to_owned()))
            .count();

        assert_eq!(result, 0);
    }

    #[test]
    fn walk_in_subdir_songs_are_listed() {
        let mut stack = DirStack::<DirOrSong, ListState>::new(vec![
            DirOrSong::name_only("dirA".to_owned()),
            DirOrSong::name_only("dirB".to_owned()),
            song("song1"),
            DirOrSong::name_only("dirC".to_owned()),
            song("song2"),
            DirOrSong::name_only("dirD".to_owned()),
            song("song3"),
            song("song4"),
        ]);

        stack.insert(["dirA"].into(), vec![song("songA1"), song("songA2")]);
        stack.insert(
            ["dirB"].into(),
            vec![DirOrSong::name_only("dirB1".to_owned()), song("songBaa")],
        );
        stack.insert(
            ["dirB", "dirB1"].into(),
            vec![song("songB1a"), song("songB1b")],
        );
        stack.insert(["dirC"].into(), vec![]);
        stack.insert(["dirD"].into(), vec![song("songD1")]);

        let result = stack.walk(&stack.current().items[1]).collect_vec();

        assert_eq!(
            result,
            vec![&song("songB1a"), &song("songB1b"), &song("songBaa")],
        );
    }

    #[test]
    fn stack_with_only_empty_dirs_yields_no_songs() {
        let mut stack = DirStack::<DirOrSong, ListState>::new(vec![
            DirOrSong::name_only("dirA".to_owned()),
            DirOrSong::name_only("dirB".to_owned()),
            DirOrSong::name_only("dirC".to_owned()),
        ]);

        stack.insert(["dirA"].into(), vec![]);
        stack.insert(["dirB"].into(), vec![]);
        stack.insert(["dirC"].into(), vec![]);

        let result = walk_all(&stack);

        assert_eq!(result.len(), 0);
    }

    #[test]
    fn walk_called_on_file_yields_only_that_file() {
        let mut stack = DirStack::<DirOrSong, ListState>::new(vec![
            DirOrSong::name_only("dirA".to_owned()),
            song("song1"),
            DirOrSong::name_only("dirB".to_owned()),
        ]);
        stack.insert(["dirA"].into(), vec![song("songA1"), song("songA2")]);
        stack.insert(["dirB"].into(), vec![song("songB1")]);
        stack.current_mut().select_idx(0, 0); // select dirA
        stack.enter();
        stack.current_mut().select_idx(1, 0); //select songA2

        let selected = stack.current().selected().unwrap();
        let result = stack.walk(selected).collect_vec();

        assert_eq!(result, vec![&song("songA2")]);
    }

    #[test]
    fn walk_called_on_empty_dir_yields_no_songs() {
        let mut stack = DirStack::<DirOrSong, ListState>::new(vec![
            DirOrSong::name_only("dirA".to_owned()),
            song("song1"),
            DirOrSong::name_only("dirB".to_owned()),
        ]);

        stack.insert(["dirA"].into(), vec![song("songA1"), song("songA2")]);
        stack.insert(["dirB"].into(), vec![]);
        stack.current_mut().select_idx(2, 0); // select dirB
        assert_eq!(stack.current().selected().unwrap().as_path(), "dirB");

        let selected = stack.current().selected().unwrap();
        let result = stack.walk(selected).collect_vec();

        assert_eq!(result.len(), 0);
    }

    #[test]
    fn walk_called_on_dir_yields_songs_in_that_dir_and_its_subdirs() {
        let mut stack = DirStack::<DirOrSong, ListState>::new(vec![
            DirOrSong::name_only("dirA".to_owned()),
            song("song1"),
            DirOrSong::name_only("dirB".to_owned()),
        ]);
        stack.insert(
            ["dirA"].into(),
            vec![
                song("songA1"),
                DirOrSong::name_only("dirA1".to_owned()),
                song("songA2"),
            ],
        );
        stack.insert(
            ["dirA", "dirA1"].into(),
            vec![song("songA1a"), song("songA1b")],
        );
        stack.insert(["dirB"].into(), vec![song("songB1")]);
        stack.current_mut().select_idx(0, 0); // select dirA
        assert_eq!(stack.current().selected().unwrap().as_path(), "dirA");

        let test = stack.current().selected().unwrap();
        let result = stack.walk(test).collect_vec();

        assert_eq!(
            result,
            vec![
                &song("songA1"),
                &song("songA1a"),
                &song("songA1b"),
                &song("songA2"),
            ]
        );
    }
}
