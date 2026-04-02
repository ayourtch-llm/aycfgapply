this is a CLI for applying the configuration changes, as seen between the two directories with git repositories,
current-configs, and target-configs, paths to which are taken from command line. Also, the process takes the three parameters,being the branch names: target-latest-branch, target-cursor-branch and current-latest branch. It also takes the ../ayurl
URL to the device serial-to-ip mapping as recorded by ../aycallhome.

First, the target-configs repo is checked on whether the target-latest-branch exists - if it does not, then exit with an error.

Then, check the current-configs repo, and current-latest branch. If that one does not exist - exit with an error.

then, check the existence of target-cursor branch on the target-configs repo. If it does not exist - create it to be
identical with the target-latest-branch.

Then, look for the files that end in .cfg and attempt to match them with the reachability information, filter
the set to only those that do have reachability.

After that, check if the corresponding files are present in the current-configs repo at the curernt-latest branch.
if they aren't - for all of them that aren't present, shell out to devices, retrieve the configs, and check them all into
the repo, with the commit message noting that.

After there is the full presence of configs, then check the configs that you did not check vs. the configs on the device,
and update - in if there are any differences. if the cli --stop-on-adhoc-changes flag is given, then stop. 
Else, commit the changes with the message that ad-hoc on-device changes were detected and continue.

Now the current-latest branch should have up-to-date configs for all the devices that are reachable and involved into change.

Now, for up to N different device (supplied by CLI argument, default value set to 1), use the library function from aycicdiff to calculate the delta, and if --interactive flag is given, show this delta to the user and ask for confirm, and abort if they did not.

if they confirmed, then apply this change as atomic to the device, and retrieve the running configuration from the device.

When you finish the batch, then commit the changes on the current-latest branch.

Repeat this cycle until there are no more changes between the target-cursor and current-latest branch. 

Then, if the target-latest is ahead of target-cursor, look at the next change in the target-configs target-latest branch, 
repeat the process above, and then advance the target-cursor branch.

Also provide the option to compile the changes directly between the target-latest branch and the current-latest, if a CLI parameter
is given.

This high level algorith will allow to bring the current configs in line with the target configs, possibly in a stepwise fashion.

