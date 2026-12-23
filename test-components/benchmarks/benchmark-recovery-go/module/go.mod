module benchmark-recovery-go

go 1.27.1

require github.com/golemcloud/golem/sdks/go/golem v0.0.0

require (
	github.com/apparentlymart/go-userdirs v0.0.0-20200915174352-b0c018a67c13 // indirect
	github.com/bytecodealliance/componentize-go v0.4.3 // indirect
	github.com/gofrs/flock v0.13.0 // indirect
	github.com/golemcloud/golem/sdks/go/core v0.1.2 // indirect
	go.bytecodealliance.org/pkg v0.2.3 // indirect
	golang.org/x/sys v0.37.0 // indirect
)

tool github.com/bytecodealliance/componentize-go

replace github.com/golemcloud/golem/sdks/go/golem => ../../../../sdks/go/golem

replace github.com/golemcloud/golem/sdks/go/core => ../../../../sdks/go/core

replace go.bytecodealliance.org/pkg => github.com/golemcloud/go-pkg v0.2.4-0.20261223165058-a37ac2bfa025
